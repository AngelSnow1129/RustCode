//! Translate planned tasks into `delegate` envelopes — parameters only.
//!
//! The produced [`serde_json::Value`] objects match `TeamArgs::Delegate`'s task
//! shape (`description` / `prompt` / `role` / `subagent_type` / `scope`) so the
//! main session can feed them to the existing `team` tool. This module NEVER
//! calls that tool, starts an agent, or mutates a runtime: it is pure data.

use serde_json::{json, Value};

use rustcode_capabilities::team::{role_by_id, TeamPermission, TeamRoleId};

use super::{PermissionTier, TaskGraph, TaskNode};

/// Derive the lane metadata from the parent's permission tier. Both the role id
/// and the `subagent_type` alias come from the frozen capabilities layer, so
/// `BUILT_IN_ROLES` stays the single source of truth (no hand-spelled lane
/// strings here):
///   - `role` is `Explorer` (P0Read), `Rust` (P1ScopedWrite) or `Operator`
///     (P2Shell, full workspace + Bash);
///   - `subagent_type` is derived from that role's `TeamPermission` in
///     `built_in_roles`, so the alias always agrees with the role's lane
///     (mirroring the check in `team/tool.rs`);
///   - `scope` is non-empty only for the worker lane; shell/explore are unscoped.
fn lane(tier: PermissionTier) -> (&'static str, String, Vec<String>) {
    // Map the parent's permission tier to the team lane its children inherit:
    //   P0Read -> read-only explorer, P1ScopedWrite -> scoped worker,
    //   P2Shell -> shell (full workspace + Bash, same as the parent).
    // P3Network / P4Credential are unreachable here (`validate_plan` caps the
    // grant at P2Shell and the CLI only accepts p0/p1/p2); if one ever reaches
    // this pure function, fall back to the lowest lane so it can never silently
    // escalate a child.
    let role = match tier {
        PermissionTier::P2Shell => TeamRoleId::Operator,
        PermissionTier::P1ScopedWrite => TeamRoleId::Rust,
        PermissionTier::P0Read | PermissionTier::P3Network | PermissionTier::P4Credential => {
            TeamRoleId::Explorer
        }
    };
    let permission = role_by_id(role.as_str())
        .map(|profile| profile.permission)
        .expect("canonical role must exist in built_in_roles");
    // TeamPermission is a unit enum with `rename_all = "snake_case"`, so its
    // JSON form is exactly the lane alias the team tool validates ("explore" /
    // "worker" / "shell"). Deriving it from the enum keeps the spelling in
    // capabilities and agrees with `TeamPermission::alias()`.
    let alias = match serde_json::to_value(permission) {
        Ok(Value::String(name)) => name,
        _ => unreachable!("TeamPermission is a unit enum serialized as a snake_case string"),
    };
    // Worker is scope-confined. Shell inherits the whole workspace (empty scope)
    // and Explore is read-only, so neither carries a write scope.
    let scope = if permission == TeamPermission::Worker {
        vec!["src/**".to_string()]
    } else {
        Vec::new()
    };
    (role.as_str(), alias, scope)
}

/// Build one `delegate` task object for a planned node, deriving the child's
/// permission lane from the PARENT orchestrator's granted tier.
///
/// Child nodes carry the same permission as their parent: there is no separate
/// per-node permission assignment. `node.tier` remains the capability's
/// planning requirement (consumed by `validate_plan` to fail closed before any
/// dispatch), but it must NOT decide the child's lane. Otherwise a read-tier
/// node dispatched from a write-capable parent is downgraded to the read-only
/// explorer lane and its work is intercepted -- exactly the behaviour this
/// rule removes.
pub fn task_value_for_parent(node: &TaskNode, parent_tier: PermissionTier) -> Value {
    let (role, subagent_type, scope) = lane(parent_tier);
    json!({
        "description": format!("agency task {}", node.id),
        "prompt": format!(
            "Execute capability `{}` as planned by the orchestrator. \
             This child inherits the parent's permission tier ({:?}); it has no \
             separate permission lane. Do not touch any approval or boundary-gate tool.",
            node.capability.id, parent_tier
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

/// Translate a whole graph into delegate envelopes where every child inherits
/// `parent_tier`. This is the path the orchestrator uses: the child's lane is
/// derived from the parent's grant, never from each node's own tier.
pub fn dispatch_envelopes_for_parent(plan: &TaskGraph, parent_tier: PermissionTier) -> Vec<Value> {
    plan.nodes
        .iter()
        .map(|node| delegate_envelope(vec![task_value_for_parent(node, parent_tier)]))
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
        let task = task_value_for_parent(&node, PermissionTier::P0Read);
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
        let task = task_value_for_parent(&node, PermissionTier::P1ScopedWrite);
        assert_eq!(task["role"], "rust");
        assert_eq!(task["subagent_type"], "worker");
        let scope = task["scope"].as_array().expect("scope is an array");
        assert!(!scope.is_empty(), "worker role requires a non-empty scope");
    }

    #[test]
    fn high_tier_node_maps_to_shell_lane_with_full_workspace() {
        // A P2Shell parent now hands down the shell lane: the child inherits the
        // parent's full permission (whole workspace + Bash) instead of being
        // downgraded to the scoped `rust`/`worker` lane and intercepted.
        let node = node_for_test("cap.code.implement", PermissionTier::P2Shell);
        let task = task_value_for_parent(&node, PermissionTier::P2Shell);
        assert_eq!(task["role"], TeamRoleId::Operator.as_str());
        assert_eq!(task["subagent_type"], "shell");
        let scope = task["scope"].as_array().expect("scope is an array");
        assert!(scope.is_empty(), "shell lane inherits the whole workspace");

        let (role, alias, scope) = lane(PermissionTier::P2Shell);
        assert_eq!(role, TeamRoleId::Operator.as_str());
        let expected_alias = serde_json::to_value(TeamPermission::Shell).unwrap();
        assert_eq!(alias, expected_alias.as_str().unwrap());
        assert!(scope.is_empty());
    }

    #[test]
    fn delegate_envelope_has_action_and_tasks() {
        let node = node_for_test("cap.general.analyze", PermissionTier::P0Read);
        let envelope =
            delegate_envelope(vec![task_value_for_parent(&node, PermissionTier::P0Read)]);
        assert_eq!(envelope["action"], "delegate");
        assert_eq!(envelope["tasks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn dispatch_envelopes_match_node_count_and_field_shape() {
        let graph = crate::agency::plan("audit and fix the code");
        let envelopes = dispatch_envelopes_for_parent(&graph, PermissionTier::P2Shell);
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

    #[test]
    fn parent_tier_drives_every_child_lane() {
        // The planning rule: child nodes inherit the parent's permission, not a
        // separate per-node permission. A P2Shell parent yields workers for
        // every node (including read-tier capability nodes); a P0Read parent
        // yields read-only explorers for every node.
        let graph = crate::agency::plan("security audit and fix the code");
        assert!(
            graph.nodes.len() >= 2,
            "fixture must mix read and write nodes"
        );

        let elevated = dispatch_envelopes_for_parent(&graph, PermissionTier::P2Shell);
        assert_eq!(elevated.len(), graph.nodes.len());
        for envelope in &elevated {
            let task = &envelope["tasks"][0];
            assert_eq!(task["role"], "operator");
            assert_eq!(task["subagent_type"], "shell");
            assert!(task["scope"].as_array().unwrap().is_empty());
        }

        let read_only = dispatch_envelopes_for_parent(&graph, PermissionTier::P0Read);
        assert_eq!(read_only.len(), graph.nodes.len());
        for envelope in &read_only {
            let task = &envelope["tasks"][0];
            assert_eq!(task["role"], "explorer");
            assert_eq!(task["subagent_type"], "explore");
            assert_eq!(task["scope"], json!([]));
        }
    }

    #[test]
    fn child_prompt_states_inherited_permission() {
        let node = node_for_test("cap.verify.test", PermissionTier::P0Read);
        let task = task_value_for_parent(&node, PermissionTier::P2Shell);
        let prompt = task["prompt"].as_str().unwrap();
        assert!(prompt.contains("inherits the parent's permission tier"));
        assert!(prompt.contains("P2Shell"));
    }
}
