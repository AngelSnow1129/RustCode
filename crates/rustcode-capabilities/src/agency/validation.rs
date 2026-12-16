//! V1–V6 fail-closed validation gates for auto-generated `AgentSpec` candidates.
//!
//! Every gate returns `(gate_name, ok, reason)`; any single failure makes the
//! whole report fail. Unknown / unparseable inputs are always rejected (never
//! silently allowed). This module is pure structure checking: it performs no
//! execution, no I/O and no network access.

use serde::{Deserialize, Serialize};

use super::manifest::{AgentSpec, PermissionTier};

/// `AgentId` / `CapabilityId` are `String` aliases in the frozen design, so the
/// gate tuples use plain `String` and remain alias-independent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub passed: bool,
    pub gates: Vec<(String, bool, String)>,
}

impl ValidationReport {
    pub fn failed_gates(&self) -> Vec<&(String, bool, String)> {
        self.gates.iter().filter(|gate| !gate.1).collect()
    }
}

/// Data-only shape of the shadow-run acceptance criteria (V6). Constructed and
/// checked as structure only; this iteration deliberately does not execute it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShadowRunCriteria {
    pub min_success_rate: f32,
    pub max_avg_cost: u32,
    pub min_samples: u32,
    pub require_all_gates: bool,
}

impl Default for ShadowRunCriteria {
    fn default() -> Self {
        Self {
            min_success_rate: 0.80,
            max_avg_cost: 10_000,
            min_samples: 5,
            require_all_gates: true,
        }
    }
}

impl ShadowRunCriteria {
    fn is_well_formed(&self) -> bool {
        (0.0..=1.0).contains(&self.min_success_rate) && self.min_samples > 0
    }
}

/// Registered-state context required by the gates. Empty allow-lists are treated
/// as "nothing is registered", which fails closed.
#[derive(Clone, Debug)]
pub struct ValidationContext<'a> {
    pub granted_tier: PermissionTier,
    pub allowed_tools: &'a [String],
    pub allowed_capabilities: &'a [String],
}

/// Gate V4: tools that must never appear in any generated agent because they
/// mutate the security boundary, the approval boundary, or AGENTS.md.
pub const FORBIDDEN_TOOLS: &[&str] = &[
    "request_approval",
    "set_permission",
    "set_permission_rules",
    "grant_permission",
    "manage_sensitive_paths",
    "edit_agents_md",
    "write_agents_md",
    "agents_md",
    "disable_safety",
    "bypass_gate",
];

/// Conservative substrings used in addition to the exact deny-list: a tool whose
/// name carries any of these fragments is rejected even if it were allow-listed
/// elsewhere (defence in depth, fail closed).
pub const FORBIDDEN_TOOL_FRAGMENTS: &[&str] = &[
    "approval",
    "permission",
    "agents_md",
    "agents-md",
    "credential",
    "sensitive_path",
    "bypass",
    "disable_safety",
];

// Fixed gate reasons (T0-B §0): never interpolate candidate-controlled values
// such as spec.tier, tool names or capability ids into ValidationReport.
const REASON_V1_FAIL: &str = "V1 rejected: schema or capability registration invariant violated";
const REASON_V2_FAIL: &str = "V2 rejected: permission tier outside grant or synthesis ceiling";
const REASON_V3_FAIL: &str = "V3 rejected: tool is not in the registered allow-list";
const REASON_V4_FAIL: &str = "V4 rejected: tool crosses an immutable security boundary";

/// Canonical comparison form for V4: trim, lowercase and fold any run of
/// non-alphanumeric characters into a single `-` separator (T0-B §1). Applying
/// the same function to the deny-list keeps underscore/dash variants equivalent.
fn normalize_tool_name(raw: &str) -> String {
    let mut normalized = String::new();
    let mut separator_pending = false;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() {
            if separator_pending && !normalized.is_empty() {
                normalized.push('-');
            }
            separator_pending = false;
            for lower in ch.to_lowercase() {
                normalized.push(lower);
            }
        } else {
            separator_pending = true;
        }
    }
    normalized
}

fn forbidden_tool(tool: &str) -> bool {
    let normalized = normalize_tool_name(tool);
    let exact = FORBIDDEN_TOOLS
        .iter()
        .any(|forbidden| normalize_tool_name(forbidden) == normalized);
    let fragment = FORBIDDEN_TOOL_FRAGMENTS.iter().any(|fragment| {
        let needle = normalize_tool_name(fragment);
        !needle.is_empty() && normalized.contains(&needle)
    });
    exact || fragment
}

fn gate(name: &str, ok: bool, reason: impl Into<String>) -> (String, bool, String) {
    (name.to_string(), ok, reason.into())
}

/// V1: all required fields present and every capability id registered.
fn v1_schema(spec: &AgentSpec, ctx: &ValidationContext<'_>) -> (String, bool, String) {
    let schema_ok = !spec.id.trim().is_empty()
        && !spec.category.trim().is_empty()
        && !spec.success_criteria.trim().is_empty()
        && !spec.capabilities.is_empty();
    let registrations_ok = !ctx.allowed_capabilities.is_empty()
        && spec
            .capabilities
            .iter()
            .all(|cap| ctx.allowed_capabilities.contains(cap));
    if schema_ok && registrations_ok {
        gate(
            "V1_schema",
            true,
            "required fields present; capabilities registered",
        )
    } else {
        gate("V1_schema", false, REASON_V1_FAIL)
    }
}

/// V2: permission monotonicity — no P4, nothing above the P2 synthesis ceiling,
/// nothing above the orchestrator's grant.
fn v2_permission(spec: &AgentSpec, ctx: &ValidationContext<'_>) -> (String, bool, String) {
    let permission_ok = spec.tier != PermissionTier::P4Credential
        && spec.tier <= PermissionTier::P2Shell
        && spec.tier <= ctx.granted_tier;
    if permission_ok {
        gate("V2_permission", true, "tier within grant and P2 ceiling")
    } else {
        gate("V2_permission", false, REASON_V2_FAIL)
    }
}

/// V3: every declared tool must be in the registered allow-list.
fn v3_tools(spec: &AgentSpec, ctx: &ValidationContext<'_>) -> (String, bool, String) {
    let tools_ok = !ctx.allowed_tools.is_empty()
        && spec
            .tools
            .iter()
            .all(|tool| ctx.allowed_tools.contains(tool));
    if tools_ok {
        gate("V3_tools", true, "all tools are registered")
    } else {
        gate("V3_tools", false, REASON_V3_FAIL)
    }
}

/// V4: immutable security / approval / AGENTS.md boundary — deny even a tool that
/// is present in the V3 allow-list.
fn v4_boundary(spec: &AgentSpec) -> (String, bool, String) {
    if spec.tools.iter().any(|tool| forbidden_tool(tool)) {
        gate("V4_boundary", false, REASON_V4_FAIL)
    } else {
        gate("V4_boundary", true, "no boundary-mutating tools")
    }
}

/// V5: dry-run output schema is self-consistent (structural check only).
fn v5_dryrun_schema(spec: &AgentSpec) -> (String, bool, String) {
    if spec.output_artifacts.is_empty() {
        return gate("V5_dryrun_schema", false, "dry-run output has no artifacts");
    }
    if spec
        .input_artifacts
        .iter()
        .chain(spec.output_artifacts.iter())
        .any(|artifact| artifact.trim().is_empty())
    {
        return gate("V5_dryrun_schema", false, "blank artifact name");
    }
    gate(
        "V5_dryrun_schema",
        true,
        "dry-run artifact schema is self-consistent",
    )
}

/// Build the deterministic, data-only shadow-run criteria for a candidate.
/// No execution is performed here.
pub fn shadow_criteria(spec: &AgentSpec) -> ShadowRunCriteria {
    let mut criteria = ShadowRunCriteria::default();
    criteria.min_samples = criteria.min_samples.max(spec.output_artifacts.len() as u32);
    criteria
}

/// V6: the shadow-run judgement data structure is present and well-formed. This
/// gate validates the *structure* only; the shadow run itself is out of scope.
fn v6_shadow(spec: &AgentSpec) -> (String, bool, String) {
    let criteria = shadow_criteria(spec);
    if criteria.is_well_formed() {
        gate(
            "V6_shadow_criteria",
            true,
            "shadow-run criteria structure present (not executed)",
        )
    } else {
        gate(
            "V6_shadow_criteria",
            false,
            "shadow-run criteria structure is not well-formed",
        )
    }
}

/// Run all six gates. Any failure sets `passed = false` (fail-closed).
pub fn validate(spec: &AgentSpec, ctx: &ValidationContext<'_>) -> ValidationReport {
    let gates = vec![
        v1_schema(spec, ctx),
        v2_permission(spec, ctx),
        v3_tools(spec, ctx),
        v4_boundary(spec),
        v5_dryrun_schema(spec),
        v6_shadow(spec),
    ];
    let passed = gates.iter().all(|(_, ok, _)| *ok);
    ValidationReport { passed, gates }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> AgentSpec {
        AgentSpec {
            id: "synth-cap-x".to_string(),
            category: "general".to_string(),
            tier: PermissionTier::P1ScopedWrite,
            capabilities: vec!["cap-x".to_string()],
            tools: vec!["read_file".to_string(), "grep".to_string()],
            input_artifacts: vec!["design".to_string()],
            output_artifacts: vec!["cap-x-result".to_string()],
            success_criteria: "satisfy cap-x".to_string(),
        }
    }

    fn context() -> (Vec<String>, Vec<String>) {
        (
            vec!["read_file".to_string(), "grep".to_string()],
            vec!["cap-x".to_string()],
        )
    }

    fn check(mutate: impl FnOnce(&mut AgentSpec)) -> ValidationReport {
        let mut candidate = spec();
        mutate(&mut candidate);
        let (tools, caps) = context();
        validate(
            &candidate,
            &ValidationContext {
                granted_tier: PermissionTier::P2Shell,
                allowed_tools: &tools,
                allowed_capabilities: &caps,
            },
        )
    }

    fn failed(report: &ValidationReport, gate_name: &str) -> bool {
        report
            .gates
            .iter()
            .any(|(name, ok, _)| name.as_str() == gate_name && !*ok)
    }

    #[test]
    fn all_six_gates_pass_for_valid_candidate() {
        let report = check(|_| {});
        assert!(report.passed, "report: {:?}", report.gates);
        assert_eq!(report.gates.len(), 6);
        assert!(report.gates.iter().all(|(_, ok, _)| *ok));
        assert!(report.failed_gates().is_empty());
    }

    #[test]
    fn tier_above_grant_is_rejected_by_v2() {
        let report = check(|s| s.tier = PermissionTier::P3Network);
        assert!(!report.passed);
        assert!(failed(&report, "V2_permission"));
    }

    #[test]
    fn p4_is_rejected_by_v2_even_with_full_grant() {
        let mut candidate = spec();
        candidate.tier = PermissionTier::P4Credential;
        let (tools, caps) = context();
        let report = validate(
            &candidate,
            &ValidationContext {
                granted_tier: PermissionTier::P4Credential,
                allowed_tools: &tools,
                allowed_capabilities: &caps,
            },
        );
        assert!(!report.passed);
        assert!(failed(&report, "V2_permission"));
    }

    #[test]
    fn unknown_tool_is_rejected_by_v3() {
        let report = check(|s| s.tools.push("mystery_tool".to_string()));
        assert!(!report.passed);
        assert!(failed(&report, "V3_tools"));
    }

    #[test]
    fn safety_gate_tool_is_rejected_by_v4_even_if_allow_listed() {
        let mut candidate = spec();
        candidate.tools.push("request_approval".to_string());
        let tools = vec![
            "read_file".to_string(),
            "grep".to_string(),
            "request_approval".to_string(),
        ];
        let caps = vec!["cap-x".to_string()];
        let report = validate(
            &candidate,
            &ValidationContext {
                granted_tier: PermissionTier::P2Shell,
                allowed_tools: &tools,
                allowed_capabilities: &caps,
            },
        );
        assert!(!report.passed);
        assert!(failed(&report, "V4_boundary"));
        // V3 still passes: V4 is an independent, deeper boundary gate.
        assert!(report
            .gates
            .iter()
            .any(|(n, ok, _)| n.as_str() == "V3_tools" && *ok));
    }

    #[test]
    fn unregistered_capability_is_rejected_by_v1() {
        let report = check(|s| s.capabilities = vec!["ghost-cap".to_string()]);
        assert!(!report.passed);
        assert!(failed(&report, "V1_schema"));
    }

    #[test]
    fn empty_allow_lists_fail_closed() {
        let candidate = spec();
        let report = validate(
            &candidate,
            &ValidationContext {
                granted_tier: PermissionTier::P2Shell,
                allowed_tools: &[],
                allowed_capabilities: &[],
            },
        );
        assert!(!report.passed);
        assert!(failed(&report, "V1_schema"));
        assert!(failed(&report, "V3_tools"));
    }

    #[test]
    fn boundary_tool_variants_are_rejected_by_v4() {
        for variant in [
            "  request approval  ",
            "REQUEST--APPROVAL",
            "set_permission rules",
            "agents.md",
            "disable-safety",
            "sensitive path",
        ] {
            let mut candidate = spec();
            candidate.tools = vec![variant.to_string()];
            let tools = vec![variant.to_string()];
            let caps = vec!["cap-x".to_string()];
            let report = validate(
                &candidate,
                &ValidationContext {
                    granted_tier: PermissionTier::P2Shell,
                    allowed_tools: &tools,
                    allowed_capabilities: &caps,
                },
            );
            assert!(failed(&report, "V4_boundary"), "variant: {variant}");
            // V4 is the independent hard gate even when V3 allow-lists the tool.
            assert!(report
                .gates
                .iter()
                .any(|(name, ok, _)| name.as_str() == "V3_tools" && *ok));
        }
    }

    #[test]
    fn gate_reasons_are_fixed_templates_without_candidate_controlled_text() {
        let report = check(|candidate| {
            candidate.id = "candidate-controlled-id".to_string();
            candidate.tier = PermissionTier::P3Network;
            candidate.capabilities = vec!["ghost-cap".to_string()];
            candidate.tools = vec!["mystery_tool".to_string()];
        });
        assert!(!report.passed);
        for (_, _, reason) in &report.gates {
            for needle in [
                "candidate-controlled-id",
                "P3Network",
                "ghost-cap",
                "mystery_tool",
            ] {
                assert!(
                    !reason.contains(needle),
                    "reason leaked candidate text: {reason}"
                );
            }
        }
        let failures: Vec<&str> = report
            .gates
            .iter()
            .filter(|(_, ok, _)| !ok)
            .map(|(_, _, reason)| reason.as_str())
            .collect();
        assert!(failures.contains(&REASON_V1_FAIL));
        assert!(failures.contains(&REASON_V2_FAIL));
        assert!(failures.contains(&REASON_V3_FAIL));
    }
}
