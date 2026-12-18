use super::manifest::{CapabilitySource, ModelTier, PermissionTier};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

// Frozen id aliases (01-design.md section 2).
pub type CapabilityId = String;
pub type AgentId = String;
pub type TeamId = String;

/// Which matching tier produced a [`CapabilityMatch`]. Derived `Ord` ranks a
/// stronger match above a weaker one (Composed < Semantic < Exact), so callers
/// can sort deterministically without re-deriving the confidence ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchTier {
    Composed,
    Semantic,
    Exact,
}

impl MatchTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Composed => "composed",
            Self::Semantic => "semantic",
            Self::Exact => "exact",
        }
    }
}

/// A registry hit. `agent` is the id of the agent that can supply the
/// capability; `confidence` is in (0, 1]. Field set is not frozen by
/// 01-design.md; see T2 handoff "contract risks".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityMatch {
    pub capability: CapabilityId,
    pub agent: AgentId,
    pub confidence: f32,
    pub tier: MatchTier,
}

impl CapabilityMatch {
    pub fn new(capability: CapabilityId, agent: AgentId, confidence: f32, tier: MatchTier) -> Self {
        Self {
            capability,
            agent,
            confidence,
            tier,
        }
    }
}

// Frozen structs (01-design.md section 2). Field names and types are unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityModule {
    pub id: CapabilityId,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub tools: Vec<String>,
    pub tier: PermissionTier,
    pub model_tier: ModelTier,
    pub preconditions: Vec<String>,
    pub success_criteria: String,
    pub cost_hint: u32,
    pub source: CapabilitySource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityReq {
    pub id: CapabilityId,
    pub tier_required: PermissionTier,
    pub artifacts: Vec<String>,
}

impl CapabilityReq {
    pub fn new(
        id: impl Into<CapabilityId>,
        tier_required: PermissionTier,
        artifacts: &[&str],
    ) -> Self {
        Self {
            id: id.into(),
            tier_required,
            artifacts: artifacts.iter().map(|item| (*item).to_string()).collect(),
        }
    }
}

// Internal table-builder for the fixed C01-C19 catalog; a struct would add
// ceremony without improving the single-call-site readability here.
#[allow(clippy::too_many_arguments)]
fn module(
    id: &str,
    inputs: &[&str],
    outputs: &[&str],
    tools: &[&str],
    tier: PermissionTier,
    model_tier: ModelTier,
    preconditions: &[&str],
    success_criteria: &str,
    cost_hint: u32,
) -> CapabilityModule {
    CapabilityModule {
        id: id.to_string(),
        inputs: inputs.iter().map(|item| (*item).to_string()).collect(),
        outputs: outputs.iter().map(|item| (*item).to_string()).collect(),
        tools: tools.iter().map(|item| (*item).to_string()).collect(),
        tier,
        model_tier,
        preconditions: preconditions
            .iter()
            .map(|item| (*item).to_string())
            .collect(),
        success_criteria: success_criteria.to_string(),
        cost_hint,
        source: CapabilitySource::BuiltIn,
    }
}

static BUILT_IN: OnceLock<Vec<CapabilityModule>> = OnceLock::new();

/// The 19 built-in capability modules referenced as C01..C19 by the task.
/// The design document does not enumerate their ids; this catalog is the T2
/// interpretation and is called out in the handoff "contract risks".
/// No module declares a boundary/safety-gate tool (V4 invariant) and none
/// exceeds `P2Shell` (V2/V4 invariant).
pub fn built_in_capabilities() -> &'static [CapabilityModule] {
    BUILT_IN.get_or_init(|| {
        vec![
            // C01
            module(
                "code-search",
                &["intent"],
                &["symbol-list"],
                &["grep", "glob", "read_file"],
                PermissionTier::P0Read,
                ModelTier::Cheap,
                &["target path within workspace"],
                "Symbols matching the intent are listed with file:line",
                1,
            ),
            // C02
            module(
                "read-file",
                &["path"],
                &["file-content"],
                &["read_file"],
                PermissionTier::P0Read,
                ModelTier::Cheap,
                &["path within workspace"],
                "Requested file content is returned verbatim",
                1,
            ),
            // C03
            module(
                "grep",
                &["pattern"],
                &["match-list"],
                &["grep"],
                PermissionTier::P0Read,
                ModelTier::Cheap,
                &["target path within workspace"],
                "All matches for the pattern are returned with file:line",
                1,
            ),
            // C04
            module(
                "glob",
                &["pattern"],
                &["path-list"],
                &["glob"],
                PermissionTier::P0Read,
                ModelTier::Cheap,
                &["target path within workspace"],
                "All paths matching the glob are listed",
                1,
            ),
            // C05
            module(
                "design-doc",
                &["design"],
                &["architecture-map"],
                &["read_file"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["design artifact provided"],
                "Architecture map covers modules, owners and boundaries",
                2,
            ),
            // C06
            module(
                "threat-model",
                &["design", "code"],
                &["threat-list"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["design artifact provided"],
                "Every high threat has an affected component and a trace",
                3,
            ),
            // C07
            module(
                "taint-trace",
                &["source", "sink"],
                &["trace-list"],
                &["grep", "read_file"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["source and sink named"],
                "Each trace connects a named source to a named sink",
                3,
            ),
            // C08
            module(
                "secret-scan",
                &["code"],
                &["secret-findings"],
                &["grep", "read_file"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["target path within workspace"],
                "Findings include file:line and never echo full secret values",
                2,
            ),
            // C09
            module(
                "rust-async-review",
                &["code"],
                &["review"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["rust source available"],
                "Review covers runtime ownership, cancellation and error paths",
                3,
            ),
            // C10
            module(
                "tui-ux-review",
                &["code"],
                &["review"],
                &["read_file"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["ui source available"],
                "Review covers layout, width and interaction state",
                2,
            ),
            // C11
            module(
                "security-review",
                &["diff", "design"],
                &["review"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["diff provided"],
                "Review covers approvals, secrets, scope and auto-execution risk",
                3,
            ),
            // C12
            module(
                "perf-profile",
                &["code"],
                &["perf-findings"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["code available"],
                "Findings name the hot path and the measured signal",
                3,
            ),
            // C13
            module(
                "test-design",
                &["code", "diff"],
                &["test-plan"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["diff provided"],
                "Test plan lists cases with expected outcomes",
                2,
            ),
            // C14
            module(
                "debug-repro",
                &["trace"],
                &["root-cause"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["trace provided"],
                "Root cause is isolated with a minimal reproduction path",
                3,
            ),
            // C15
            module(
                "migration-compat",
                &["diff"],
                &["compat-review"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["diff provided"],
                "Review covers wire and import compatibility",
                2,
            ),
            // C16
            module(
                "docs-write",
                &["design", "review"],
                &["docs"],
                &["read_file", "edit_file"],
                PermissionTier::P1ScopedWrite,
                ModelTier::Balanced,
                &["write scope is disjoint"],
                "Docs are written only inside the assigned scope",
                2,
            ),
            // C17
            module(
                "release-check",
                &["diff"],
                &["release-report"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Cheap,
                &["diff provided"],
                "Report covers build, tests and branch hygiene",
                1,
            ),
            // C18
            module(
                "schema-validate",
                &["spec"],
                &["validation-report"],
                &["read_file"],
                PermissionTier::P0Read,
                ModelTier::Cheap,
                &["spec provided"],
                "Validation report lists every checked field and its verdict",
                1,
            ),
            // C19
            module(
                "feedback-synthesize",
                &["metrics"],
                &["optimization-candidates"],
                &["read_file"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["metrics provided"],
                "Output is a candidate list only, with no mutation performed",
                2,
            ),
            // ---- C20-C28: embeddable expert-team capabilities ----------------
            // Modeled after the department/role organization of agency-agents-zh:
            // full-stack, CTF, reverse engineering, data and release lanes. Each
            // module stays <= P2Shell and declares no boundary gate tool (V2/V4).
            // C20
            module(
                "fullstack-api-design",
                &["spec"],
                &["api-contract"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["spec provided"],
                "Contract lists endpoints, methods, schemas and error cases",
                3,
            ),
            // C21
            module(
                "fullstack-frontend",
                &["design", "api-contract"],
                &["web-ui"],
                &["read_file", "edit_file"],
                PermissionTier::P1ScopedWrite,
                ModelTier::Capable,
                &["write scope is disjoint"],
                "UI is written inside the assigned scope and consumes the contract",
                3,
            ),
            // C22
            module(
                "fullstack-persistence",
                &["spec"],
                &["db-schema"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["spec provided"],
                "Schema covers entities, indexes and migration safety",
                3,
            ),
            // C23
            module(
                "ctf-recon",
                &["challenge"],
                &["attack-surface"],
                &["read_file", "grep", "bash"],
                PermissionTier::P2Shell,
                ModelTier::Capable,
                &["challenge artifacts provided"],
                "Surface lists entry points, file types and protections",
                3,
            ),
            // C24
            module(
                "ctf-exploit",
                &["attack-surface"],
                &["exploit-plan"],
                &["read_file", "grep", "bash"],
                PermissionTier::P2Shell,
                ModelTier::Reasoning,
                &["attack surface provided"],
                "Plan names the vulnerability class and a bounded local proof",
                4,
            ),
            // C25
            module(
                "ctf-crypto",
                &["ciphertext", "hint"],
                &["crypto-analysis"],
                &["read_file", "bash"],
                PermissionTier::P2Shell,
                ModelTier::Reasoning,
                &["ciphertext provided"],
                "Analysis identifies scheme, key weakness and a local recovery step",
                4,
            ),
            // C26
            module(
                "reverse-static",
                &["binary"],
                &["control-flow-map"],
                &["read_file", "bash"],
                PermissionTier::P2Shell,
                ModelTier::Capable,
                &["binary provided"],
                "Map lists functions, imports and reconstructed control flow",
                3,
            ),
            // C27
            module(
                "reverse-refactor",
                &["control-flow-map"],
                &["refactor-plan"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Capable,
                &["control flow map provided"],
                "Plan maps reconstructed logic to a behavior-equivalent structure",
                3,
            ),
            // C28
            module(
                "data-pipeline",
                &["spec"],
                &["etl-plan"],
                &["read_file", "grep"],
                PermissionTier::P0Read,
                ModelTier::Balanced,
                &["spec provided"],
                "Plan covers sources, transforms, sinks and idempotency",
                2,
            ),
        ]
    })
}

pub fn capability_by_id(id: &str) -> Option<&'static CapabilityModule> {
    built_in_capabilities()
        .iter()
        .find(|module| module.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_catalog_has_twenty_eight_unique_ids() {
        let catalog = built_in_capabilities();
        assert_eq!(catalog.len(), 28);
        let mut ids: Vec<&str> = catalog.iter().map(|module| module.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 28);
    }

    #[test]
    fn expert_team_capabilities_are_registered() {
        // Full-stack / CTF / reverse / data lanes must be discoverable by id so
        // intent resolution and gap-driven synthesis can reference them.
        for id in [
            "fullstack-api-design",
            "fullstack-frontend",
            "fullstack-persistence",
            "ctf-recon",
            "ctf-exploit",
            "ctf-crypto",
            "reverse-static",
            "reverse-refactor",
            "data-pipeline",
        ] {
            assert!(capability_by_id(id).is_some(), "missing capability: {id}");
        }
    }

    #[test]
    fn built_in_modules_are_well_formed_and_within_tier_limit() {
        for module in built_in_capabilities() {
            assert!(!module.id.is_empty());
            assert!(!module.inputs.is_empty(), "{} has no inputs", module.id);
            assert!(!module.outputs.is_empty(), "{} has no outputs", module.id);
            assert!(!module.tools.is_empty(), "{} has no tools", module.id);
            assert!(
                !module.success_criteria.is_empty(),
                "{} has no criteria",
                module.id
            );
            assert!(
                module.tier <= PermissionTier::P2Shell,
                "{} exceeds P2",
                module.id
            );
            assert_eq!(module.source, CapabilitySource::BuiltIn);
            assert!(
                module.tools.iter().all(|tool| !matches!(
                    tool.as_str(),
                    "deny_sensitive_paths" | "worker_scope_gate" | "request_approval"
                )),
                "{} declares a boundary gate tool",
                module.id
            );
        }
    }

    #[test]
    fn lookup_and_match_constructors_are_stable() {
        let threat = capability_by_id("threat-model").unwrap();
        assert_eq!(threat.outputs, vec!["threat-list".to_string()]);
        assert!(capability_by_id("does-not-exist").is_none());

        let req = CapabilityReq::new("threat-model", PermissionTier::P0Read, &["design", "code"]);
        assert_eq!(
            req.artifacts,
            vec!["design".to_string(), "code".to_string()]
        );

        let hit = CapabilityMatch::new(
            "threat-model".to_string(),
            "security-auditor".to_string(),
            1.0,
            MatchTier::Exact,
        );
        assert_eq!(hit.tier, MatchTier::Exact);
        assert!(MatchTier::Exact > MatchTier::Semantic);
        assert!(MatchTier::Semantic > MatchTier::Composed);
    }
}
