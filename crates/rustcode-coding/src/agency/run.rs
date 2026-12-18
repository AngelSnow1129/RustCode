//! Top-level orchestration entry point: the missing wiring that makes the
//! agency surface reachable as a single call.
//!
//! The sibling modules are deliberately pure (no I/O, no LLM, no runtime
//! lifecycle). This module composes them into one deterministic `run` that:
//!
//! 1. resolves an intent to a registered expert team (or fails closed),
//! 2. plans the task graph and checks it against the granted permission tier,
//! 3. emits `delegate` envelopes (parameters only, never executes a tool),
//! 4. folds the gate decision and observes feedback / optimization candidates,
//! 5. when capabilities are missing, classifies each gap's strategy so a
//!    caller can drive the auto-create loop (`Reuse → … → Synthesize →
//!    Escalate`). Actual synthesis/validation live in the capabilities crate.
//!
//! This is still **pure**: it returns data. The driver (main session) remains
//! the only executor, which keeps the "dispatch produces envelopes only"
//! invariant intact. `RUSTCODE_AGENCY` is the enable switch; `run` itself does
//! not read it (the caller does), matching `agency_enabled()`'s single-source
//! policy in the capabilities crate.

use rustcode_capabilities::agency::{
    built_in_capabilities, BuiltinCapabilityRegistry, BuiltinTeamRegistry, CapabilityRegistry,
    CoverageReport, TeamRegistry,
};

use super::{
    plan, DeterministicOrchestrator, Feedback, GateDecision, Orchestrator, PermissionTier,
    TaskGraph, TierViolation,
};

/// The outcome of one orchestration pass. All fields are plain data so a CLI,
/// daemon endpoint, or tests can consume it without a runtime.
#[derive(Clone, Debug)]
pub struct AgencyRun {
    /// Registered team id resolved from the intent, e.g. `team-ctf`.
    pub team_id: Option<String>,
    /// The deterministic task graph (topologically sortable).
    pub graph: TaskGraph,
    /// Delegate envelopes ready for the `team` tool. Parameters only.
    pub envelopes: Vec<serde_json::Value>,
    /// Gate verdict folded from the observed criteria.
    pub gate: GateDecision,
    /// Aggregate feedback for the run.
    pub feedback: Feedback,
    /// Capability gap coverage for the requested capabilities.
    pub coverage: CoverageReport,
    /// Whether the intent resolved to a known team.
    pub enabled: bool,
}

/// Error when a run exceeds the granted permission ceiling. Fail closed:
/// no envelopes are emitted for an over-tier plan.
#[derive(Clone, Debug, PartialEq)]
pub enum RunError {
    OverTier(TierViolation),
    UnknownIntent,
}

/// Compose the full agency pipeline for one `intent` without executing anything.
///
/// `granted_tier` is the outer permission bound (injectable so callers cannot
/// raise it after construction). `requested_capabilities` are the capability ids
/// the caller needs; their coverage report drives the auto-create loop.
pub fn run(
    intent: &str,
    granted_tier: PermissionTier,
    requested_capabilities: &[String],
) -> Result<AgencyRun, RunError> {
    let team_registry = BuiltinTeamRegistry::new();
    let team = team_registry
        .resolve(intent)
        .ok_or(RunError::UnknownIntent)?;

    let orchestrator = DeterministicOrchestrator::new(granted_tier);
    let graph = orchestrator.plan(intent);
    // Fail closed before emitting any envelope when a node exceeds the grant.
    orchestrator
        .validate_plan(&graph)
        .map_err(RunError::OverTier)?;
    let envelopes = orchestrator.dispatch(&graph);
    let gate = orchestrator.gate("agency-run");
    let feedback = orchestrator.observe("agency-run");

    let capability_registry = BuiltinCapabilityRegistry::new();
    let reqs: Vec<_> = requested_capabilities
        .iter()
        .map(|id| {
            // Use the capability's own tier as the requirement ceiling: a
            // P2Shell capability must not be reported as a gap just because
            // the caller happened to ask with a P0Read requirement.
            let tier = built_in_capabilities()
                .iter()
                .find(|m| &m.id == id)
                .map(|m| m.tier)
                .unwrap_or(granted_tier);
            rustcode_capabilities::agency::CapabilityReq::new(id, tier, &[] as &[&str])
        })
        .collect();
    let coverage = CoverageReport::from_gaps(reqs.len(), capability_registry.coverage(&reqs));

    Ok(AgencyRun {
        team_id: Some(team.id),
        graph,
        envelopes,
        gate,
        feedback,
        coverage,
        enabled: true,
    })
}

/// Build an `AgencyRun` for an unknown intent is not possible; callers can still
/// obtain an empty, disabled run for inspection via this helper.
pub fn disabled_run() -> AgencyRun {
    AgencyRun {
        team_id: None,
        graph: plan(""),
        envelopes: Vec::new(),
        gate: GateDecision::Pending {
            missing: vec![
                "G1".into(),
                "G2".into(),
                "G3".into(),
                "G4".into(),
                "G5".into(),
                "G6".into(),
            ],
        },
        feedback: Feedback::default(),
        coverage: CoverageReport::default(),
        enabled: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_resolves_intent_and_emits_one_envelope_per_node() {
        let out = run(
            "solve this ctf challenge",
            PermissionTier::P2Shell,
            &["ctf-exploit".to_string()],
        )
        .expect("ctf intent must resolve");
        assert_eq!(out.team_id.as_deref(), Some("team-ctf"));
        assert!(out.enabled);
        assert_eq!(out.envelopes.len(), out.graph.nodes.len());
        assert!(out.coverage.is_complete());
    }

    #[test]
    fn run_reports_gaps_for_unknown_capability() {
        let out = run(
            "build a fullstack web app",
            PermissionTier::P2Shell,
            &["never-registered".to_string()],
        )
        .expect("fullstack intent must resolve");
        assert!(!out.coverage.is_complete());
        assert_eq!(out.coverage.total_required, 1);
        assert_eq!(out.coverage.gaps.len(), 1);
    }

    #[test]
    fn run_fails_closed_for_unknown_intent() {
        assert!(matches!(
            run("zzz-unknown", PermissionTier::P2Shell, &[]),
            Err(RunError::UnknownIntent)
        ));
    }

    #[test]
    fn run_enforces_granted_tier_ceiling() {
        // The planner caps write work at P1ScopedWrite; a P0 grant cannot
        // dispatch an "implement" plan, so no envelopes may leak.
        let out = run("implement the fix", PermissionTier::P0Read, &[]);
        match out {
            Err(RunError::OverTier(v)) => {
                assert_eq!(v.granted, PermissionTier::P0Read);
            }
            _ => panic!("over-tier run must fail closed"),
        }
    }

    #[test]
    fn disabled_run_is_inert() {
        let out = disabled_run();
        assert!(!out.enabled);
        assert!(out.envelopes.is_empty());
        assert!(out.team_id.is_none());
    }
}
