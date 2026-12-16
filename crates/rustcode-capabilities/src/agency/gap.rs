//! Capability-gap data types and the deterministic disposition strategy ladder.
//!
//! Pure data + pure functions only: no LLM, no network, no filesystem, no
//! dependency on `rustcode-coding` / `rustcode-cli` (01-design section 1).

use serde::{Deserialize, Serialize};

use super::capability::CapabilityReq;
use super::manifest::PermissionTier;

/// Hard ceiling for every auto-generated agent (01-design section 4.2 / AC7).
/// Defined here so the strategy ladder and the synthesizer share one source of
/// truth without introducing a module cycle.
pub const SYNTHESIS_TIER_CAP: PermissionTier = PermissionTier::P2Shell;

/// Minimum match confidence to reuse an existing module unchanged.
pub const REUSE_THRESHOLD: f32 = 0.90;
/// Minimum match confidence to extend an existing module.
pub const EXTEND_THRESHOLD: f32 = 0.70;
/// Minimum match confidence to specialize an existing module.
pub const SPECIALIZE_THRESHOLD: f32 = 0.40;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GapKind {
    Missing,
    Insufficient,
    PermissionBlocked,
    Conflicting,
}

/// `AgentId` is a `String` alias in the frozen design; spelling it out keeps this
/// module independent of which sibling module re-exports the alias.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityGap {
    pub req: CapabilityReq,
    pub kind: GapKind,
    pub best_match: Option<(String, f32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Strategy {
    Reuse,
    Extend,
    Specialize,
    Synthesize,
    Escalate,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageReport {
    pub total_required: usize,
    pub covered: usize,
    pub gaps: Vec<CapabilityGap>,
}

impl CoverageReport {
    /// Build a report from the total number of required capabilities and the
    /// detected gaps. A requirement with no gap counts as covered.
    pub fn from_gaps(total_required: usize, gaps: Vec<CapabilityGap>) -> Self {
        let covered = total_required.saturating_sub(gaps.len());
        Self {
            total_required,
            covered,
            gaps,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.gaps.is_empty()
    }
}

/// Choose how to dispose of a gap, in strict preference order:
/// Reuse -> Extend -> Specialize -> Synthesize -> Escalate.
///
/// Safety short-circuits run first (01-design section 4.2): a P4/credential
/// request, a request above the orchestrator's grant, or a request above the P2
/// synthesis ceiling never enters the deterministic synthesis path and escalates.
/// Conflicting / permission-blocked gaps also escalate, since no deterministic
/// template can arbitrate them.
pub fn choose_strategy(gap: &CapabilityGap, granted_tier: PermissionTier) -> Strategy {
    let required = gap.req.tier_required;
    if required == PermissionTier::P4Credential
        || required > granted_tier
        || required > SYNTHESIS_TIER_CAP
    {
        return Strategy::Escalate;
    }
    if matches!(gap.kind, GapKind::Conflicting | GapKind::PermissionBlocked) {
        return Strategy::Escalate;
    }
    match gap.best_match.as_ref() {
        Some((_, score)) if *score >= REUSE_THRESHOLD => Strategy::Reuse,
        Some((_, score)) if *score >= EXTEND_THRESHOLD => Strategy::Extend,
        Some((_, score)) if *score >= SPECIALIZE_THRESHOLD => Strategy::Specialize,
        _ => Strategy::Synthesize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: &str, tier: PermissionTier) -> CapabilityReq {
        CapabilityReq {
            id: id.to_string(),
            tier_required: tier,
            artifacts: vec!["design".to_string()],
        }
    }

    fn gap(kind: GapKind, tier: PermissionTier, best: Option<(&str, f32)>) -> CapabilityGap {
        CapabilityGap {
            req: req("cap-x", tier),
            kind,
            best_match: best.map(|(id, score)| (id.to_string(), score)),
        }
    }

    #[test]
    fn strategy_ladder_is_ordered_reuse_extend_specialize_synthesize() {
        let grant = PermissionTier::P2Shell;
        assert_eq!(
            choose_strategy(
                &gap(
                    GapKind::Missing,
                    PermissionTier::P1ScopedWrite,
                    Some(("a", 0.95))
                ),
                grant
            ),
            Strategy::Reuse
        );
        assert_eq!(
            choose_strategy(
                &gap(
                    GapKind::Insufficient,
                    PermissionTier::P1ScopedWrite,
                    Some(("a", 0.75))
                ),
                grant
            ),
            Strategy::Extend
        );
        assert_eq!(
            choose_strategy(
                &gap(
                    GapKind::Insufficient,
                    PermissionTier::P1ScopedWrite,
                    Some(("a", 0.55))
                ),
                grant
            ),
            Strategy::Specialize
        );
        assert_eq!(
            choose_strategy(
                &gap(GapKind::Missing, PermissionTier::P1ScopedWrite, None),
                grant
            ),
            Strategy::Synthesize
        );
    }

    #[test]
    fn p4_and_tiers_above_grant_or_cap_escalate() {
        assert_eq!(
            choose_strategy(
                &gap(
                    GapKind::Missing,
                    PermissionTier::P4Credential,
                    Some(("a", 0.99))
                ),
                PermissionTier::P4Credential
            ),
            Strategy::Escalate
        );
        assert_eq!(
            choose_strategy(
                &gap(GapKind::Missing, PermissionTier::P2Shell, None),
                PermissionTier::P1ScopedWrite
            ),
            Strategy::Escalate
        );
        // Even with a generous grant, tiers above P2 never auto-synthesize.
        assert_eq!(
            choose_strategy(
                &gap(GapKind::Missing, PermissionTier::P3Network, None),
                PermissionTier::P4Credential
            ),
            Strategy::Escalate
        );
    }

    #[test]
    fn conflicting_and_permission_blocked_escalate() {
        assert_eq!(
            choose_strategy(
                &gap(
                    GapKind::Conflicting,
                    PermissionTier::P0Read,
                    Some(("a", 0.99))
                ),
                PermissionTier::P2Shell
            ),
            Strategy::Escalate
        );
        assert_eq!(
            choose_strategy(
                &gap(GapKind::PermissionBlocked, PermissionTier::P0Read, None),
                PermissionTier::P2Shell
            ),
            Strategy::Escalate
        );
    }

    #[test]
    fn coverage_report_counts_covered_requests() {
        let mut report =
            CoverageReport::from_gaps(3, vec![gap(GapKind::Missing, PermissionTier::P0Read, None)]);
        assert_eq!(report.covered, 2);
        assert!(!report.is_complete());
        report.gaps.clear();
        assert!(report.is_complete());
    }
}
