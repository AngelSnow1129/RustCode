//! Deterministic intent -> task-graph planner (pure function).
//!
//! `plan` never calls an LLM and never reads the filesystem: it maps keywords in
//! the intent text to capability ids through a fixed rule table. Dependencies
//! live only inside [`TaskGraph`] (invariant 5); members are never wired to each
//! other directly.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use super::{CapabilityId, CapabilityReq, PermissionTier};

/// One unit of planned work. The capability requirement and permission tier are
/// the frozen capabilities-layer types; dependencies are task ids, not direct
/// member references. `Clone` lets the orchestrator build a fail-closed graph
/// containing only compliant nodes before delegating (T2-T4 M3).
#[derive(Clone, Debug)]
pub struct TaskNode {
    pub id: String,
    pub capability: CapabilityReq,
    pub tier: PermissionTier,
    pub dependencies: BTreeSet<String>,
}

/// A DAG of [`TaskNode`]s plus the original intent it was derived from.
#[derive(Clone, Debug)]
pub struct TaskGraph {
    pub nodes: Vec<TaskNode>,
    pub intent: String,
}

/// Returned when the graph cannot be topologically ordered (a cycle, or a
/// dependency pointing at an unknown task id). Fail-closed: no partial order is
/// ever returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CycleError {
    pub unresolved: Vec<String>,
}

impl CycleError {
    fn new(unresolved: Vec<String>) -> Self {
        Self { unresolved }
    }
}

impl fmt::Display for CycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "task graph is not a DAG; unresolved or cyclic nodes: {:?}",
            self.unresolved
        )
    }
}

impl std::error::Error for CycleError {}

impl TaskGraph {
    /// Kahn's algorithm. Uses ordered maps and a stable queue so the result is
    /// deterministic for a given graph. Returns task ids in dependency-first
    /// order, or [`CycleError`] if a cycle / dangling dependency is present.
    pub fn topo_sort(&self) -> Result<Vec<String>, CycleError> {
        let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
        let mut outgoing: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for node in &self.nodes {
            indegree.entry(node.id.clone()).or_insert(0);
            outgoing.entry(node.id.clone()).or_default();
        }

        for node in &self.nodes {
            for dep in &node.dependencies {
                if !indegree.contains_key(dep) {
                    return Err(CycleError::new(vec![dep.clone()]));
                }
                *indegree
                    .get_mut(&node.id)
                    .expect("node was registered above") += 1;
                outgoing
                    .get_mut(dep)
                    .expect("dependency was registered above")
                    .push(node.id.clone());
            }
        }

        let mut ready: VecDeque<String> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| id.clone())
            .collect();

        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some(id) = ready.pop_front() {
            order.push(id.clone());
            if let Some(next) = outgoing.get(&id) {
                for successor in next {
                    let degree = indegree
                        .get_mut(successor)
                        .expect("successor was registered above");
                    *degree -= 1;
                    if *degree == 0 {
                        ready.push_back(successor.clone());
                    }
                }
            }
        }

        if order.len() != self.nodes.len() {
            let unresolved: Vec<String> = indegree
                .iter()
                .filter(|(_, degree)| **degree > 0)
                .map(|(id, _)| id.clone())
                .collect();
            return Err(CycleError::new(unresolved));
        }

        Ok(order)
    }
}

/// A deterministic mapping rule: if any keyword appears in the (lowercased)
/// intent, emit a task requiring `capability` at `tier`.
struct Rule {
    keywords: &'static [&'static str],
    capability: &'static str,
    tier: PermissionTier,
}

/// Least-privilege ceiling applied by this deterministic planner. No rule may
/// emit a node above `P1ScopedWrite`.
///
/// The effective ceiling for every generated node is
/// `min(owner grant, SYNTHESIS_TIER_CAP, PLANNER_TIER_CAP)`:
///   - owner grant: `DeterministicOrchestrator::granted_tier()` (outer bound),
///   - `SYNTHESIS_TIER_CAP = P2Shell` (capabilities hard ceiling, `agency/gap.rs`),
///   - `PLANNER_TIER_CAP = P1ScopedWrite` (this planner's least-privilege cap).
///
///   All three are construction-time / compile-time constants, never runtime
///   configurable (T0-B; T9 "P2 上限").
const PLANNER_TIER_CAP: PermissionTier = PermissionTier::P1ScopedWrite;

// Read-only analysis first, scoped-write last. Tier stays <= PLANNER_TIER_CAP;
// the orchestrator's granted_tier() is the outer bound (see orchestrator.rs).
const RULES: &[Rule] = &[
    Rule {
        keywords: &[
            "security", "audit", "review", "secure", "vulnerab", "安全", "审计", "审查",
        ],
        capability: "cap.security.audit",
        tier: PermissionTier::P0Read,
    },
    Rule {
        keywords: &["test", "spec", "coverage", "verify", "测试", "单测", "验证"],
        capability: "cap.verify.test",
        tier: PermissionTier::P0Read,
    },
    Rule {
        keywords: &[
            "search", "find", "locate", "explore", "trace", "查找", "搜索", "探索", "追踪",
        ],
        capability: "cap.code.explore",
        tier: PermissionTier::P0Read,
    },
    Rule {
        keywords: &[
            "refactor",
            "implement",
            "fix",
            "edit",
            "build",
            "重构",
            "实现",
            "修复",
            "改",
        ],
        capability: "cap.code.implement",
        tier: PLANNER_TIER_CAP,
    },
    Rule {
        keywords: &["doc", "document", "文档", "说明"],
        capability: "cap.doc.write",
        tier: PLANNER_TIER_CAP,
    },
];

const FALLBACK_CAPABILITY: &str = "cap.general.analyze";

fn node_for(capability: CapabilityId, tier: PermissionTier) -> TaskNode {
    TaskNode {
        id: format!("task-{capability}"),
        capability: CapabilityReq {
            id: capability,
            tier_required: tier,
            artifacts: Vec::new(),
        },
        tier,
        dependencies: BTreeSet::new(),
    }
}

/// Pure intent -> [`TaskGraph`] mapping. Same intent always yields the same
/// graph. Write-tier tasks depend on read-tier tasks so analysis precedes
/// mutation; all dependencies stay inside the graph.
pub fn plan(intent: &str) -> TaskGraph {
    let lowered = intent.to_ascii_lowercase();
    let mut nodes: Vec<TaskNode> = Vec::new();

    for rule in RULES {
        if rule.keywords.iter().any(|kw| lowered.contains(*kw)) {
            nodes.push(node_for(rule.capability.to_string(), rule.tier));
        }
    }

    if nodes.is_empty() {
        nodes.push(node_for(
            FALLBACK_CAPABILITY.to_string(),
            PermissionTier::P0Read,
        ));
    }

    let read_ids: Vec<String> = nodes
        .iter()
        .filter(|node| node.tier == PermissionTier::P0Read)
        .map(|node| node.id.clone())
        .collect();

    if !read_ids.is_empty() {
        for node in nodes
            .iter_mut()
            .filter(|node| node.tier > PermissionTier::P0Read)
        {
            for read_id in &read_ids {
                node.dependencies.insert(read_id.clone());
            }
        }
    }

    TaskGraph {
        nodes,
        intent: intent.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, tier: PermissionTier, deps: &[&str]) -> TaskNode {
        let mut task = node_for(id.to_string(), tier);
        task.id = id.to_string();
        task.dependencies = deps.iter().map(|dep| dep.to_string()).collect();
        task
    }

    fn signature(graph: &TaskGraph) -> Vec<(String, PermissionTier, Vec<String>)> {
        graph
            .nodes
            .iter()
            .map(|n| {
                (
                    n.id.clone(),
                    n.tier,
                    n.dependencies.iter().cloned().collect(),
                )
            })
            .collect()
    }

    #[test]
    fn topo_sort_returns_dependencies_first() {
        let graph = TaskGraph {
            nodes: vec![
                node("c", PermissionTier::P0Read, &["b"]),
                node("a", PermissionTier::P0Read, &[]),
                node("b", PermissionTier::P0Read, &["a"]),
            ],
            intent: "fixture".into(),
        };
        assert_eq!(graph.topo_sort().unwrap(), vec!["a", "b", "c"]);
    }

    #[test]
    fn topo_sort_detects_a_cycle() {
        let graph = TaskGraph {
            nodes: vec![
                node("a", PermissionTier::P0Read, &["b"]),
                node("b", PermissionTier::P0Read, &["a"]),
            ],
            intent: "fixture".into(),
        };
        let err = graph.topo_sort().unwrap_err();
        assert_eq!(err.unresolved, vec!["a", "b"]);
    }

    #[test]
    fn topo_sort_rejects_a_dangling_dependency() {
        let graph = TaskGraph {
            nodes: vec![node("a", PermissionTier::P0Read, &["missing"])],
            intent: "fixture".into(),
        };
        assert_eq!(graph.topo_sort().unwrap_err().unresolved, vec!["missing"]);
    }

    #[test]
    fn planner_cap_is_named_and_bounds_every_rule() {
        // L1: named cap is the single source of truth for planner tiers and
        // stays at or below both the synthesis hard cap and P1 least privilege.
        assert_eq!(PLANNER_TIER_CAP, PermissionTier::P1ScopedWrite);
        assert!(PLANNER_TIER_CAP <= rustcode_capabilities::agency::gap::SYNTHESIS_TIER_CAP);
        for rule in RULES {
            assert!(rule.tier <= PLANNER_TIER_CAP);
        }
    }

    #[test]
    fn plan_is_deterministic_and_bounded_by_p1() {
        let a = plan("audit the code and fix the tests");
        let b = plan("audit the code and fix the tests");
        assert_eq!(signature(&a), signature(&b));
        assert!(a.nodes.iter().all(|n| n.tier <= PLANNER_TIER_CAP));
        // The scoped-write node depends on every read-only node.
        let reads: Vec<String> = a
            .nodes
            .iter()
            .filter(|n| n.tier == PermissionTier::P0Read)
            .map(|n| n.id.clone())
            .collect();
        for write in a.nodes.iter().filter(|n| n.tier > PermissionTier::P0Read) {
            for read in &reads {
                assert!(write.dependencies.contains(read));
            }
        }
        // The produced graph is a valid DAG.
        assert!(a.topo_sort().is_ok());
    }

    #[test]
    fn unknown_intent_yields_one_read_node() {
        let graph = plan("zzz totally unrelated zzz");
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].tier, PermissionTier::P0Read);
        assert!(graph.nodes[0].dependencies.is_empty());
    }
}
