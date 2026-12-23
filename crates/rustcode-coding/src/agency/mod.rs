//! Agency orchestration layer (L2 / coding).
//!
//! This module is **pure orchestration**: it turns an intent into a [`TaskGraph`]
//! and translates that graph into `delegate` envelopes for the existing `team`
//! tool. It never executes a tool, starts an agent, or owns a runtime lifecycle.
//! The main session (or a later wiring step) is the only executor.
//!
//! Frozen contract: `01-design.md` sections 1 / 3 / 4. Mounting is gated in
//! `lib.rs` by the `agency` feature / `RUSTCODE_AGENCY` env (owned by task T5),
//! so this module is not part of the default build.

mod dispatch;
mod feedback;
mod gate;
mod orchestrator;
mod planner;
mod run;

// Single, concentrated dependency point on the capabilities data layer so a
// module-layout change in rustcode-capabilities only needs to be fixed here.
// These are the frozen types from 01-design.md section 2.
pub use rustcode_capabilities::agency::{CapabilityId, CapabilityReq, PermissionTier};

pub use dispatch::{delegate_envelope, dispatch_envelopes_for_parent, task_value_for_parent};
pub use feedback::{CapabilityStat, Feedback, OptimizationCandidate};
pub use gate::{GateCriterion, GateDecision, GateId, GateReport};
pub use orchestrator::{DeterministicOrchestrator, InjectedOps, Orchestrator, TierViolation};
pub use planner::{plan, CycleError, TaskGraph, TaskNode};
pub use run::{
    disabled_run, dispose_gaps, run, AgencyRun, GapDisposition, RunError, SynthesizedCandidate,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_are_wired_end_to_end() {
        // PermissionTier is ordered (invariant 1) and bounded by P2Shell here.
        assert!(PermissionTier::P0Read <= PermissionTier::P2Shell);
        // plan -> dispatch is a pure, side-effect-free pipeline.
        let graph = plan("security review and fix");
        assert!(!graph.nodes.is_empty());
        let envelopes = dispatch_envelopes_for_parent(&graph, PermissionTier::P2Shell);
        assert_eq!(envelopes.len(), graph.nodes.len());
        for envelope in &envelopes {
            assert_eq!(envelope["action"], "delegate");
        }
    }
}
