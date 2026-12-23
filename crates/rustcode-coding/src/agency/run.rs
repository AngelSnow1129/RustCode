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
//! 5. when capabilities are missing, disposes each gap through the auto-create
//!    loop (`Reuse → … → Synthesize → Escalate`): `Synthesize` gaps produce a
//!    deterministic `AgentSpec` candidate checked by all six V1-V6 gates and
//!    carrying provenance. All synthesis/validation live in the capabilities
//!    crate; this module only wires them together and emits data.
//!
//! This is still **pure**: it returns data. The driver (main session) remains
//! the only executor, which keeps the "dispatch produces envelopes only"
//! invariant intact. `RUSTCODE_AGENCY` is the enable switch; `run` itself does
//! not read it (the caller does), matching `agency_enabled()`'s single-source
//! policy in the capabilities crate.

use rustcode_capabilities::agency::{
    built_in_capabilities, choose_strategy,
    synthesize::{
        build_provenance, synthesize, template_for, Provenance, READ_ONLY_TEMPLATE,
        SCOPED_WRITE_TEMPLATE, SHELL_TEMPLATE,
    },
    validation::{validate, ValidationContext, ValidationReport},
    AgentSpec, BuiltinCapabilityRegistry, BuiltinTeamRegistry, CapabilityGap, CoverageReport,
    Strategy, TeamRegistry,
};
use serde::{Deserialize, Serialize};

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
    /// Per-gap disposition and (when admitted) synthesized candidate.
    pub dispositions: Vec<GapDisposition>,
    /// Whether the intent resolved to a known team.
    pub enabled: bool,
}

/// A deterministic candidate produced for a `Strategy::Synthesize` gap.
/// Candidates are DATA ONLY: nothing is admitted into any registry here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SynthesizedCandidate {
    pub spec: AgentSpec,
    pub provenance: Provenance,
    pub validation: ValidationReport,
}

/// How one capability gap is disposed of, in strict preference order
/// (Reuse → Extend → Specialize → Synthesize → Escalate).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GapDisposition {
    pub gap: CapabilityGap,
    pub strategy: Strategy,
    /// Present only when `strategy == Synthesize` and all six V1-V6 gates pass.
    pub candidate: Option<SynthesizedCandidate>,
}

/// Drive the auto-create loop for every gap in `coverage` without touching any
/// registry, executing tools, or calling an LLM.
///
/// For `Strategy::Synthesize`, the candidate is validated against the union of
/// the frozen synthesis templates' tools and the *post-create* capability set
/// (built-ins plus the gap's own capability id): synthesis is precisely the act
/// of proposing a new capability, so validating against only already-registered
/// capabilities would reject every missing capability by construction.
/// Permission, boundary and schema gates stay fail-closed; a rejected candidate
/// yields `candidate: None` rather than a weaker spec.
pub fn dispose_gaps(
    coverage: &CoverageReport,
    granted_tier: PermissionTier,
) -> Vec<GapDisposition> {
    let allowed_tools: Vec<String> = [&READ_ONLY_TEMPLATE, &SCOPED_WRITE_TEMPLATE, &SHELL_TEMPLATE]
        .into_iter()
        .flat_map(|template| template.tools.iter().copied())
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let base_capabilities: Vec<String> = built_in_capabilities()
        .iter()
        .map(|module| module.id.clone())
        .collect();

    coverage
        .gaps
        .iter()
        .map(|gap| {
            let strategy = choose_strategy(gap, granted_tier);
            let candidate = if strategy == Strategy::Synthesize {
                let template = template_for(gap.req.tier_required);
                synthesize(&gap.req, template).ok().and_then(|spec| {
                    let mut allowed_capabilities = base_capabilities.clone();
                    allowed_capabilities.push(gap.req.id.clone());
                    let validation = validate(
                        &spec,
                        &ValidationContext {
                            granted_tier,
                            allowed_tools: &allowed_tools,
                            allowed_capabilities: &allowed_capabilities,
                        },
                    );
                    validation.passed.then(|| {
                        let provenance = build_provenance(
                            &format!("auto-create:{}", gap.req.id),
                            "template-v1",
                            &spec.success_criteria,
                            None,
                            validation.clone(),
                        );
                        SynthesizedCandidate {
                            spec,
                            provenance,
                            validation,
                        }
                    })
                })
            } else {
                None
            };
            GapDisposition {
                gap: gap.clone(),
                strategy,
                candidate,
            }
        })
        .collect()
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
    // Pass the grant so a capability whose tier exceeds the caller's ceiling is
    // reported as PermissionBlocked (and escalates) instead of counting as
    // covered. The frozen trait `coverage` has no grant parameter.
    let coverage = CoverageReport::from_gaps(
        reqs.len(),
        capability_registry.coverage_with_grant(&reqs, granted_tier),
    );
    let dispositions = dispose_gaps(&coverage, granted_tier);

    Ok(AgencyRun {
        team_id: Some(team.id),
        graph,
        envelopes,
        gate,
        feedback,
        coverage,
        dispositions,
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
        dispositions: Vec::new(),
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
        assert!(out.dispositions.is_empty());
    }

    #[test]
    fn dispose_gaps_synthesizes_and_validates_missing_capability() {
        use rustcode_capabilities::agency::{CapabilityReq, GapKind};
        let req = CapabilityReq::new(
            "cap.brand-new",
            PermissionTier::P1ScopedWrite,
            &[] as &[&str],
        );
        let gap = CapabilityGap {
            req: req.clone(),
            kind: GapKind::Missing,
            best_match: None,
        };
        let report = CoverageReport::from_gaps(1, vec![gap]);
        let before = built_in_capabilities().len();

        let dispositions = dispose_gaps(&report, PermissionTier::P2Shell);
        assert_eq!(dispositions.len(), 1);
        let d = &dispositions[0];
        assert_eq!(d.gap, report.gaps[0]);
        assert_eq!(d.strategy, Strategy::Synthesize);
        let candidate = d
            .candidate
            .as_ref()
            .expect("missing capability must synthesize");
        assert!(
            candidate.validation.passed,
            "{:?}",
            candidate.validation.gates
        );
        assert_eq!(candidate.validation.gates.len(), 6);
        assert_eq!(candidate.spec.tier, PermissionTier::P1ScopedWrite);
        assert_eq!(candidate.spec.capabilities, vec![req.id.clone()]);
        assert!(!candidate.spec.tools.contains(&"bash".to_string()));
        assert_eq!(candidate.provenance.task_id, "auto-create:cap.brand-new");
        assert_eq!(candidate.provenance.prompt_hash.len(), 16);
        assert_eq!(candidate.provenance.validation, candidate.validation);

        // Pure data: no registry mutation.
        assert_eq!(built_in_capabilities().len(), before);
        assert!(!built_in_capabilities().iter().any(|m| m.id == req.id));
    }

    #[test]
    fn dispose_gaps_escalates_unsafe_or_over_grant_without_candidate() {
        use rustcode_capabilities::agency::{CapabilityReq, GapKind};
        let req = |id: &str, tier| CapabilityReq::new(id, tier, &[] as &[&str]);
        let gap = |req, kind| CapabilityGap {
            req,
            kind,
            best_match: None,
        };
        let cases = vec![
            (
                gap(
                    req("cap.cred", PermissionTier::P4Credential),
                    GapKind::Missing,
                ),
                PermissionTier::P4Credential,
            ),
            (
                gap(req("cap.net", PermissionTier::P3Network), GapKind::Missing),
                PermissionTier::P4Credential,
            ),
            (
                gap(req("cap.shell", PermissionTier::P2Shell), GapKind::Missing),
                PermissionTier::P1ScopedWrite,
            ),
            (
                gap(req("cap.ok", PermissionTier::P0Read), GapKind::Conflicting),
                PermissionTier::P2Shell,
            ),
            (
                gap(
                    req("cap.ok", PermissionTier::P0Read),
                    GapKind::PermissionBlocked,
                ),
                PermissionTier::P2Shell,
            ),
        ];
        for (gap, grant) in cases {
            let report = CoverageReport::from_gaps(1, vec![gap.clone()]);
            let dispositions = dispose_gaps(&report, grant);
            assert_eq!(dispositions.len(), 1);
            assert_eq!(
                dispositions[0].strategy,
                Strategy::Escalate,
                "gap {}",
                gap.req.id
            );
            assert!(
                dispositions[0].candidate.is_none(),
                "escalated gap must not synthesize"
            );
        }
    }

    #[test]
    fn dispose_gaps_respects_grant_ceiling_for_admitted_candidate() {
        use rustcode_capabilities::agency::{CapabilityReq, GapKind};
        let req = CapabilityReq::new("cap.read", PermissionTier::P0Read, &[] as &[&str]);
        let report = CoverageReport::from_gaps(
            1,
            vec![CapabilityGap {
                req,
                kind: GapKind::Missing,
                best_match: None,
            }],
        );
        let dispositions = dispose_gaps(&report, PermissionTier::P0Read);
        let candidate = dispositions[0]
            .candidate
            .as_ref()
            .expect("P0 gap within P0 grant must synthesize");
        assert_eq!(dispositions[0].strategy, Strategy::Synthesize);
        assert_eq!(candidate.spec.tier, PermissionTier::P0Read);
        assert_eq!(
            candidate.spec.tools,
            vec![
                "read_file".to_string(),
                "grep".to_string(),
                "glob".to_string(),
                "list_directory".to_string(),
            ]
        );
    }

    #[test]
    fn run_reports_permission_blocked_gap_under_low_grant() {
        use rustcode_capabilities::agency::GapKind;
        let out = run(
            "explore the codebase",
            PermissionTier::P0Read,
            &["ctf-exploit".to_string()],
        )
        .expect("explore intent must resolve at P0");
        assert_eq!(out.coverage.total_required, 1);
        assert_eq!(out.coverage.covered, 0);
        assert_eq!(out.coverage.gaps.len(), 1);
        assert_eq!(out.coverage.gaps[0].kind, GapKind::PermissionBlocked);
        assert_eq!(out.dispositions.len(), 1);
        assert_eq!(out.dispositions[0].strategy, Strategy::Escalate);
        assert!(out.dispositions[0].candidate.is_none());
    }

    #[test]
    fn run_attaches_dispositions_for_gaps() {
        let out = run(
            "build a fullstack web app",
            PermissionTier::P2Shell,
            &["never-registered".to_string()],
        )
        .expect("fullstack intent must resolve");
        assert_eq!(out.dispositions.len(), 1);
        assert_eq!(out.dispositions[0].strategy, Strategy::Synthesize);
        let candidate = out.dispositions[0]
            .candidate
            .as_ref()
            .expect("unknown capability must produce a validated candidate");
        assert!(candidate.validation.passed);
        assert_eq!(
            candidate.spec.capabilities,
            vec!["never-registered".to_string()]
        );
        assert!(candidate.spec.tier <= PermissionTier::P2Shell);
    }
}
