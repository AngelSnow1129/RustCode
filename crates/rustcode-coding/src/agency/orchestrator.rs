//! Orchestrator trait (frozen signature) plus a deterministic, testable skeleton.
//!
//! The orchestrator holds the `granted_tier` (the outer permission bound) and
//! routes all four operations through injectable dependencies, so tests can
//! replace planning / dispatch / gate / observe without a runtime or LLM.
//! The grant is fixed at construction and exposed read-only via
//! [`DeterministicOrchestrator::granted_tier`]; it cannot be raised afterwards
//! (T0-B construction-time injection).

use serde_json::Value;

use super::{
    dispatch_envelopes_for_parent, plan, Feedback, GateDecision, GateId, PermissionTier, TaskGraph,
};

/// Frozen contract from `01-design.md` section 3. Signatures must not change.
pub trait Orchestrator {
    fn plan(&self, intent: &str) -> TaskGraph;
    fn dispatch(&self, plan: &TaskGraph) -> Vec<Value>; // delegate envelopes
    fn gate(&self, run_id: &str) -> GateDecision;
    fn observe(&self, run_id: &str) -> Feedback;
}

/// Injectable operations. Defaults are the pure functions in this crate;
/// `gate` / `observe` are fail-closed placeholders until a real data source is
/// wired in by the owner. Tests may replace any operation.
/// The dispatch op receives the parent's granted tier so every child inherits
/// the parent's permission lane instead of a separate per-node permission.
type DispatchFn = Box<dyn Fn(&TaskGraph, PermissionTier) -> Vec<Value>>;

pub struct InjectedOps {
    pub plan: Box<dyn Fn(&str) -> TaskGraph>,
    pub dispatch: DispatchFn,
    pub gate: Box<dyn Fn(&str) -> GateDecision>,
    pub observe: Box<dyn Fn(&str) -> Feedback>,
}

impl Default for InjectedOps {
    fn default() -> Self {
        Self {
            plan: Box::new(plan),
            dispatch: Box::new(dispatch_envelopes_for_parent),
            gate: Box::new(|_| GateDecision::Pending {
                missing: GateId::ALL
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            }),
            observe: Box::new(|_| Feedback::default()),
        }
    }
}

/// Explicit, fail-closed error when a planned node exceeds the granted tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierViolation {
    pub granted: PermissionTier,
    pub requested: PermissionTier,
    pub task_id: String,
}

/// A concrete orchestrator skeleton. It only computes/decides; execution stays
/// with the main session (invariant 4).
pub struct DeterministicOrchestrator {
    // Private on purpose (T0-B): only `new` / `with_ops` may write the ceiling.
    // Exposed read-only through `granted_tier()` so a `&mut` holder cannot raise
    // the bound after construction (G4/T9 M1).
    granted_tier: PermissionTier,
    ops: InjectedOps,
}

impl DeterministicOrchestrator {
    /// Construct with the parent's permission grant. Any tier is accepted as
    /// data, but the dispatch path only ever hands down lanes up to P2Shell:
    /// a P3Network/P4Credential grant is not synthesized into an elevated child
    /// lane (invariant 2, gap.rs), and `dispatch::lane` fails closed to the
    /// lowest lane for those values. Callers wanting to cap the grant should
    /// pass P0Read..=P2Shell explicitly.
    pub fn new(granted_tier: PermissionTier) -> Self {
        Self {
            granted_tier,
            ops: InjectedOps::default(),
        }
    }

    pub fn with_ops(granted_tier: PermissionTier, ops: InjectedOps) -> Self {
        Self { granted_tier, ops }
    }

    /// Read-only view of the outer permission bound. The field is private and
    /// set once at construction; callers get a copy, never a `&mut`, so the
    /// ceiling cannot be raised downstream (T0-B / G4 M1 / T9 M-1).
    pub fn granted_tier(&self) -> PermissionTier {
        self.granted_tier
    }

    /// Check a graph against the granted tier before any dispatch. Returns the
    /// first offending node, or `Ok(())`. This is where over-tier work is
    /// blocked (invariant 1). Reads the ceiling through the read-only accessor.
    pub fn validate_plan(&self, graph: &TaskGraph) -> Result<(), TierViolation> {
        for node in &graph.nodes {
            if node.tier > self.granted_tier() {
                return Err(TierViolation {
                    granted: self.granted_tier(),
                    requested: node.tier,
                    task_id: node.id.clone(),
                });
            }
        }
        Ok(())
    }
}

impl Orchestrator for DeterministicOrchestrator {
    fn plan(&self, intent: &str) -> TaskGraph {
        (self.ops.plan)(intent)
    }

    /// Delegate envelopes for a plan, fail-closed against the granted tier
    /// (G4 M3). `validate_plan` always runs first: a fully compliant graph is
    /// forwarded unchanged; if any node is over-tier, only nodes at or below
    /// the granted tier are kept and the over-tier nodes are dropped. When
    /// *every* node is over-tier this returns an empty `Vec` (no envelopes).
    /// `dispatch` only builds parameters (invariant 4), so dropping a node here
    /// never executes work and no over-tier envelope can reach the team tool.
    /// The `Orchestrator` trait signature is unchanged.
    fn dispatch(&self, graph: &TaskGraph) -> Vec<Value> {
        if self.validate_plan(graph).is_ok() {
            return (self.ops.dispatch)(graph, self.granted_tier());
        }
        let filtered = TaskGraph {
            nodes: graph
                .nodes
                .iter()
                .filter(|node| node.tier <= self.granted_tier())
                .cloned()
                .collect(),
            intent: graph.intent.clone(),
        };
        if filtered.nodes.is_empty() {
            Vec::new()
        } else {
            (self.ops.dispatch)(&filtered, self.granted_tier())
        }
    }

    fn gate(&self, run_id: &str) -> GateDecision {
        (self.ops.gate)(run_id)
    }

    fn observe(&self, run_id: &str) -> Feedback {
        (self.ops.observe)(run_id)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use crate::agency::{GateCriterion, TaskNode};

    fn graph_with_tier(tier: PermissionTier) -> TaskGraph {
        use std::collections::BTreeSet;

        use crate::agency::{CapabilityId, CapabilityReq};

        let cap: CapabilityId = "cap.fixture".into();
        TaskGraph {
            nodes: vec![TaskNode {
                id: "task-cap.fixture".into(),
                capability: CapabilityReq {
                    id: cap,
                    tier_required: tier,
                    artifacts: Vec::new(),
                },
                tier,
                dependencies: BTreeSet::new(),
            }],
            intent: "fixture".into(),
        }
    }

    fn graph_with_tiers(tiers: &[(&str, PermissionTier)]) -> TaskGraph {
        use std::collections::BTreeSet;

        use crate::agency::CapabilityReq;

        TaskGraph {
            nodes: tiers
                .iter()
                .map(|(id, tier)| TaskNode {
                    id: (*id).to_string(),
                    capability: CapabilityReq {
                        id: format!("cap.{id}"),
                        tier_required: *tier,
                        artifacts: Vec::new(),
                    },
                    tier: *tier,
                    dependencies: BTreeSet::new(),
                })
                .collect(),
            intent: "fixture".into(),
        }
    }

    #[test]
    fn over_tier_plan_is_rejected() {
        let orchestrator = DeterministicOrchestrator::new(PermissionTier::P0Read);
        let graph = graph_with_tier(PermissionTier::P1ScopedWrite);
        assert_eq!(
            orchestrator.validate_plan(&graph),
            Err(TierViolation {
                granted: PermissionTier::P0Read,
                requested: PermissionTier::P1ScopedWrite,
                task_id: "task-cap.fixture".into(),
            })
        );
        // A P2Shell grant accepts the same graph.
        let elevated = DeterministicOrchestrator::new(PermissionTier::P2Shell);
        assert!(elevated.validate_plan(&graph).is_ok());
    }

    #[test]
    fn granted_tier_is_read_only_after_construction() {
        // M1: the accessor reports the construction-time ceiling and there is
        // no setter; downstream code cannot raise the bound.
        let orchestrator = DeterministicOrchestrator::new(PermissionTier::P1ScopedWrite);
        assert_eq!(orchestrator.granted_tier(), PermissionTier::P1ScopedWrite);
        let with_ops =
            DeterministicOrchestrator::with_ops(PermissionTier::P2Shell, InjectedOps::default());
        assert_eq!(with_ops.granted_tier(), PermissionTier::P2Shell);
        // validate_plan reads the very same bound through the accessor.
        assert!(orchestrator
            .validate_plan(&graph_with_tier(PermissionTier::P1ScopedWrite))
            .is_ok());
        assert!(orchestrator
            .validate_plan(&graph_with_tier(PermissionTier::P2Shell))
            .is_err());
    }

    #[test]
    fn dispatch_drops_over_tier_nodes_and_is_empty_when_all_over_tier() {
        // M3: fail-closed dispatch. A P0Read grant keeps only compliant nodes
        // from a mixed graph; a fully over-tier graph yields zero envelopes.
        let orchestrator = DeterministicOrchestrator::new(PermissionTier::P0Read);
        let mixed = graph_with_tiers(&[
            ("read", PermissionTier::P0Read),
            ("write", PermissionTier::P1ScopedWrite),
            ("shell", PermissionTier::P2Shell),
        ]);
        let envelopes = orchestrator.dispatch(&mixed);
        assert_eq!(envelopes.len(), 1, "only the compliant node is delegated");
        assert_eq!(envelopes[0]["action"], "delegate");
        let tasks = envelopes[0]["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert!(
            tasks[0]["description"].as_str().unwrap().contains("read"),
            "the surviving envelope is the read-tier task"
        );

        let all_over = graph_with_tiers(&[
            ("write", PermissionTier::P1ScopedWrite),
            ("shell", PermissionTier::P2Shell),
        ]);
        assert!(
            orchestrator.dispatch(&all_over).is_empty(),
            "all over-tier -> empty Vec, no envelope leaks"
        );
    }

    #[test]
    fn child_lane_follows_parent_tier_not_node_tier() {
        // Planning rule: a child carries the parent's permission, never a
        // separate per-node permission. A P2Shell parent hands down the shell
        // lane (whole workspace + Bash) even when the node's own tier is
        // P0Read -- the child is no longer downgraded and intercepted.
        let orchestrator = DeterministicOrchestrator::new(PermissionTier::P2Shell);
        let graph = graph_with_tier(PermissionTier::P0Read);
        let envelopes = orchestrator.dispatch(&graph);
        let tasks = envelopes[0]["tasks"].as_array().unwrap();
        assert_eq!(tasks[0]["role"], "operator");
        assert_eq!(tasks[0]["subagent_type"], "shell");
        assert!(tasks[0]["scope"].as_array().unwrap().is_empty());
    }

    #[test]
    fn read_only_parent_dispatches_read_only_children() {
        // Conversely, a P0Read parent can only hand down P0Read: a write-capable
        // node never reaches dispatch (validate_plan fails the whole graph).
        let orchestrator = DeterministicOrchestrator::new(PermissionTier::P0Read);
        let graph = graph_with_tier(PermissionTier::P0Read);
        let envelopes = orchestrator.dispatch(&graph);
        let tasks = envelopes[0]["tasks"].as_array().unwrap();
        assert_eq!(tasks[0]["role"], "explorer");
        assert_eq!(tasks[0]["subagent_type"], "explore");
    }

    #[test]
    fn default_gate_is_fail_closed_not_approved() {
        let orchestrator = DeterministicOrchestrator::new(PermissionTier::P2Shell);
        assert!(matches!(
            orchestrator.gate("run-1"),
            GateDecision::Pending { .. }
        ));
    }

    #[test]
    fn all_four_operations_route_to_injected_dependencies() {
        let plan_calls = Rc::new(Cell::new(0));
        let dispatch_calls = Rc::new(Cell::new(0));

        let pc = Rc::clone(&plan_calls);
        let dc = Rc::clone(&dispatch_calls);
        let ops = InjectedOps {
            plan: Box::new(move |intent| {
                pc.set(pc.get() + 1);
                graph_with_tier_for_intent(intent)
            }),
            dispatch: Box::new(move |_graph, _parent_tier| {
                dc.set(dc.get() + 1);
                vec![serde_json::json!({"injected": true})]
            }),
            gate: Box::new(|_| GateDecision::Reject {
                failed: vec!["G4".into()],
            }),
            observe: Box::new(|_| Feedback {
                success_rate: 0.42,
                ..Default::default()
            }),
        };

        let orchestrator = DeterministicOrchestrator::with_ops(PermissionTier::P2Shell, ops);
        let _: &dyn Orchestrator = &orchestrator; // trait is object-safe

        let graph = orchestrator.plan("anything");
        assert_eq!(graph.intent, "injected-intent");
        let envelopes = orchestrator.dispatch(&graph);
        assert_eq!(envelopes, vec![serde_json::json!({"injected": true})]);
        assert_eq!(
            orchestrator.gate("run-9"),
            GateDecision::Reject {
                failed: vec!["G4".into()]
            }
        );
        assert_eq!(orchestrator.observe("run-9").success_rate, 0.42);
        assert_eq!(plan_calls.get(), 1);
        assert_eq!(dispatch_calls.get(), 1);
    }

    fn graph_with_tier_for_intent(_intent: &str) -> TaskGraph {
        let mut graph = graph_with_tier(PermissionTier::P0Read);
        graph.intent = "injected-intent".into();
        graph
    }

    #[test]
    fn injected_gate_criterion_folds_into_decision() {
        let report = crate::agency::GateReport {
            criteria: vec![GateCriterion::pass(GateId::G1)],
        };
        assert_eq!(report.decision(), GateDecision::Approve);
    }
}
