//! Translate planned tasks into `delegate` envelopes — parameters only.
//!
//! The produced [`serde_json::Value`] objects match `TeamArgs::Delegate`'s task
//! shape (`description` / `prompt` / `role` / `subagent_type` / `scope`) so the
//! main session can feed them to the existing `team` tool. This module NEVER
//! calls that tool, starts an agent, or mutates a runtime: it is pure data.

use serde_json::{json, Value};

use rustcode_capabilities::team::{role_by_id, TeamPermission, TeamRoleId};

use super::{PermissionTier, TaskGraph, TaskNode};

/// Derive the lane metadata from a node's permission tier. Both the role id and
/// the `subagent_type` alias come from the frozen capabilities layer, so
/// `BUILT_IN_ROLES` stays the single source of truth (no hand-spelled
/// `"explorer"` / `"explore"` / `"rust"` / `"worker"` strings here):
///   - `role` is `TeamRoleId::Explorer.as_str()` (read-only) or
///     `TeamRoleId::Rust.as_str()` (scoped-write or above);
///   - `subagent_type` is derived from that role's `TeamPermission` in
///     `built_in_roles`, so the alias always agrees with the role's lane
///     (mirroring the check in `team/tool.rs`);
///   - `scope` is empty for the explore lane and non-empty for the worker lane.
fn lane(tier: PermissionTier) -> (&'static str, String, Vec<String>) {
    let role = if tier == PermissionTier::P0Read {
        TeamRoleId::Explorer
    } else {
        TeamRoleId::Rust
    };
    let permission = role_by_id(role.as_str())
        .map(|profile| profile.permission)
        .expect("canonical role must exist in built_in_roles");
    // TeamPermission is a frozen unit enum with `rename_all = "snake_case"`, so
    // its JSON form is exactly the lane alias the team tool validates ("explore"
    // / "worker"). Deriving it from the enum keeps the spelling in capabilities.
    let alias = match serde_json::to_value(permission) {
        Ok(Value::String(name)) => name,
        _ => unreachable!("TeamPermission is a unit enum serialized as a snake_case string"),
    };
    let scope = if permission == TeamPermission::Worker {
        vec!["src/**".to_string()]
    } else {
        Vec::new()
    };
    (role.as_str(), alias, scope)
}

/// Build one `delegate` task object for a planned node.
pub fn task_value(node: &TaskNode) -> Value {
    let (role, subagent_type, scope) = lane(node.tier);
    json!({
        "description": format!("agency task {}", node.id),
        "prompt": format!(
            "Execute capability `{}` at permission tier {:?} as planned by the orchestrator. \
             Do not touch any approval or boundary-gate tool.",
            node.capability.id, node.tier
        ),
        "role": role,
        "subagent_type": subagent_type,
        "scope": scope,
    })
}

/// Wrap task objects in the `action = "delegate"` envelope the `team` tool
/// expects. Purely structural; no execution happens here.
pub fn delegate_envelope(tasks: Vec<Value>) -> Value {
    json!({ "action": "delegate", "tasks": tasks })
}

/// Translate a whole graph into one delegate envelope per node, in the graph's
/// declared node order (which `planner::plan` builds read-first). Dependency
/// ordering is validated separately via [`TaskGraph::topo_sort`]; this function
/// deliberately stays total and never silently drops a node.
pub fn dispatch_envelopes(plan: &TaskGraph) -> Vec<Value> {
    plan.nodes
        .iter()
        .map(|node| delegate_envelope(vec![task_value(node)]))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::agency::CapabilityReq;

    fn node_for_test(capability: &str, tier: PermissionTier) -> TaskNode {
        TaskNode {
            id: format!("task-{capability}"),
            capability: CapabilityReq {
                id: capability.to_string(),
                tier_required: tier,
                artifacts: Vec::new(),
            },
            tier,
            dependencies: BTreeSet::new(),
        }
    }

    #[test]
    fn read_only_task_has_explore_lane_and_no_scope() {
        let node = TaskNode {
            id: "task-cap.security.audit".into(),
            capability: CapabilityReq {
                id: "cap.security.audit".into(),
                tier_required: PermissionTier::P0Read,
                artifacts: Vec::new(),
            },
            tier: PermissionTier::P0Read,
            dependencies: BTreeSet::new(),
        };
        let task = task_value(&node);
        assert_eq!(task["role"], "explorer");
        assert_eq!(task["subagent_type"], "explore");
        assert_eq!(task["scope"], json!([]));
        assert!(task["description"]
            .as_str()
            .unwrap()
            .contains("task-cap.security.audit"));
        assert!(task["prompt"]
            .as_str()
            .unwrap()
            .contains("cap.security.audit"));
    }

    #[test]
    fn write_task_has_worker_lane_and_non_empty_scope() {
        let node = node_for_test("cap.code.implement", PermissionTier::P1ScopedWrite);
        let task = task_value(&node);
        assert_eq!(task["role"], "rust");
        assert_eq!(task["subagent_type"], "worker");
        let scope = task["scope"].as_array().expect("scope is an array");
        assert!(!scope.is_empty(), "worker role requires a non-empty scope");
    }

    #[test]
    fn high_tier_node_is_safely_downgraded_to_rust_worker_lane() {
        // 安全降级 (safe downgrade): a high-tier P2Shell planning node is routed
        // to the ordinary `rust`/`worker` lane with a non-empty write scope. The
        // team lane is intentionally capped at the two built-in permissions —
        // no elevated lane is ever synthesized from a high-tier plan node.
        let node = node_for_test("cap.code.implement", PermissionTier::P2Shell);
        let task = task_value(&node);
        assert_eq!(task["role"], TeamRoleId::Rust.as_str());
        // Pin the concrete alias value in the test; production `lane()` derives
        // it from TeamPermission instead of spelling it out.
        assert_eq!(task["subagent_type"], "worker");
        let scope = task["scope"].as_array().expect("scope is an array");
        assert!(!scope.is_empty(), "worker lane needs a non-empty scope");

        // The alias is derived from the role's built-in permission, so it
        // agrees with the role's lane rather than being a hand-spelled literal.
        let (role, alias, scope) = lane(PermissionTier::P2Shell);
        assert_eq!(role, TeamRoleId::Rust.as_str());
        let expected_alias = serde_json::to_value(TeamPermission::Worker).unwrap();
        assert_eq!(alias, expected_alias.as_str().unwrap());
        assert!(!scope.is_empty());
    }

    #[test]
    fn delegate_envelope_has_action_and_tasks() {
        let node = node_for_test("cap.general.analyze", PermissionTier::P0Read);
        let envelope = delegate_envelope(vec![task_value(&node)]);
        assert_eq!(envelope["action"], "delegate");
        assert_eq!(envelope["tasks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn dispatch_envelopes_match_node_count_and_field_shape() {
        let graph = crate::agency::plan("audit and fix the code");
        let envelopes = dispatch_envelopes(&graph);
        assert_eq!(envelopes.len(), graph.nodes.len());
        for envelope in envelopes {
            assert_eq!(envelope["action"], "delegate");
            let tasks = envelope["tasks"].as_array().unwrap();
            assert_eq!(tasks.len(), 1);
            let task = &tasks[0];
            for field in ["description", "prompt", "role", "subagent_type", "scope"] {
                assert!(task.get(field).is_some(), "missing delegate field: {field}");
            }
            assert!(!task["description"].as_str().unwrap().is_empty());
            assert!(!task["prompt"].as_str().unwrap().is_empty());
        }
    }
}
