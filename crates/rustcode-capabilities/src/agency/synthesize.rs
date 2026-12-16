//! Deterministic, template-driven `AgentSpec` synthesis.
//!
//! No LLM is called, no network request is made, and no clock / randomness is
//! read: the same `CapabilityReq` + template always yields the same candidate.
//! The generated `tier` is hard-capped at `P2Shell` (01-design section 4.2 / AC7).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use super::capability::CapabilityReq;
use super::gap::SYNTHESIS_TIER_CAP;
use super::manifest::{AgentSpec, PermissionTier};
use super::validation::ValidationReport;

/// Provenance attached to every admitted agent (01-design section 2 / AC8).
/// `AgentId` is a `String` alias in the frozen design.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub task_id: String,
    pub model: String,
    pub prompt_hash: String,
    pub parent: Option<String>,
    pub validation: ValidationReport,
}

/// Stable hash of a prompt using only the standard library (no new dependency).
/// `DefaultHasher` is deterministic within a build, which is sufficient for
/// provenance comparison; it is not a cryptographic digest.
pub fn prompt_hash(prompt: &str) -> String {
    let mut hasher = DefaultHasher::new();
    prompt.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

pub fn build_provenance(
    task_id: &str,
    model: &str,
    prompt: &str,
    parent: Option<String>,
    validation: ValidationReport,
) -> Provenance {
    Provenance {
        task_id: task_id.to_string(),
        model: model.to_string(),
        prompt_hash: prompt_hash(prompt),
        parent,
        validation,
    }
}

/// A frozen domain template: which tools a candidate may declare, the maximum
/// tier it may carry, and the deterministic success-criteria suffix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SynthesisTemplate {
    pub category: &'static str,
    pub tools: &'static [&'static str],
    pub tier_cap: PermissionTier,
    pub criteria_suffix: &'static str,
}

pub const READ_ONLY_TEMPLATE: SynthesisTemplate = SynthesisTemplate {
    category: "read-only",
    tools: &["read_file", "grep", "glob", "list_directory"],
    tier_cap: PermissionTier::P0Read,
    criteria_suffix: "report findings only, no writes",
};

pub const SCOPED_WRITE_TEMPLATE: SynthesisTemplate = SynthesisTemplate {
    category: "scoped-write",
    tools: &["read_file", "grep", "glob", "edit_file", "write_file"],
    tier_cap: PermissionTier::P1ScopedWrite,
    criteria_suffix: "write only the declared output artifacts",
};

pub const SHELL_TEMPLATE: SynthesisTemplate = SynthesisTemplate {
    category: "shell",
    tools: &[
        "read_file",
        "grep",
        "glob",
        "edit_file",
        "write_file",
        "bash",
    ],
    tier_cap: PermissionTier::P2Shell,
    criteria_suffix: "scope shell use to the declared artifacts",
};

/// Pick the least-privileged template that can host the requested tier.
pub fn template_for(tier: PermissionTier) -> &'static SynthesisTemplate {
    match tier {
        PermissionTier::P0Read => &READ_ONLY_TEMPLATE,
        PermissionTier::P1ScopedWrite => &SCOPED_WRITE_TEMPLATE,
        _ => &SHELL_TEMPLATE,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SynthesisError {
    /// P4 credentials are never auto-generated (01-design section 4.2).
    CredentialTier,
    /// Any tier above the P2 synthesis ceiling must escalate.
    TierAboveCap {
        requested: PermissionTier,
        cap: PermissionTier,
    },
}

fn sorted_unique(input: &[String]) -> Vec<String> {
    let mut values = input.to_vec();
    values.sort();
    values.dedup();
    values
}

fn deterministic_agent_id(cap_id: &str, category: &str) -> String {
    let slug: String = cap_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "cap" } else { slug };
    let mut hasher = DefaultHasher::new();
    cap_id.hash(&mut hasher);
    category.hash(&mut hasher);
    format!("synth-{slug}-{:016x}", hasher.finish())
}

/// Synthesize a deterministic `AgentSpec` candidate from a capability request
/// and a domain template. Never calls an LLM, never touches the network.
pub fn synthesize(
    req: &CapabilityReq,
    template: &SynthesisTemplate,
) -> Result<AgentSpec, SynthesisError> {
    if req.tier_required == PermissionTier::P4Credential {
        return Err(SynthesisError::CredentialTier);
    }
    if req.tier_required > SYNTHESIS_TIER_CAP {
        return Err(SynthesisError::TierAboveCap {
            requested: req.tier_required,
            cap: SYNTHESIS_TIER_CAP,
        });
    }

    // Even if a caller supplies an over-privileged template, the final tier is
    // clamped by both the template ceiling and the global P2 ceiling.
    let tier = req
        .tier_required
        .min(template.tier_cap)
        .min(SYNTHESIS_TIER_CAP);

    let mut capabilities = vec![req.id.clone()];
    capabilities.sort();
    capabilities.dedup();

    Ok(AgentSpec {
        id: deterministic_agent_id(&req.id, template.category),
        category: template.category.to_string(),
        tier,
        capabilities,
        tools: template
            .tools
            .iter()
            .map(|tool| (*tool).to_string())
            .collect(),
        input_artifacts: sorted_unique(&req.artifacts),
        output_artifacts: vec![format!("{}-result", req.id)],
        success_criteria: format!(
            "satisfy capability '{}'; {}",
            req.id, template.criteria_suffix
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: &str, tier: PermissionTier) -> CapabilityReq {
        CapabilityReq {
            id: id.to_string(),
            tier_required: tier,
            artifacts: vec![
                "design".to_string(),
                "design".to_string(),
                "code".to_string(),
            ],
        }
    }

    #[test]
    fn synthesis_is_deterministic() {
        let req = req("taint-trace", PermissionTier::P1ScopedWrite);
        let template = *template_for(req.tier_required);
        let first = synthesize(&req, &template).unwrap();
        let second = synthesize(&req, &template).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first.input_artifacts,
            vec!["code".to_string(), "design".to_string()]
        );
    }

    #[test]
    fn tier_never_exceeds_p2_and_is_clamped_by_template() {
        // Request P1 but use the read-only template: tier clamps down to P0.
        let candidate = synthesize(
            &req("secret-scan", PermissionTier::P1ScopedWrite),
            &READ_ONLY_TEMPLATE,
        )
        .unwrap();
        assert_eq!(candidate.tier, PermissionTier::P0Read);

        // A P2 request with the shell template stays exactly at the P2 ceiling.
        let candidate =
            synthesize(&req("shell-cap", PermissionTier::P2Shell), &SHELL_TEMPLATE).unwrap();
        assert_eq!(candidate.tier, PermissionTier::P2Shell);
        assert!(candidate.tier <= SYNTHESIS_TIER_CAP);
    }

    #[test]
    fn p4_and_network_tiers_are_rejected() {
        assert_eq!(
            synthesize(&req("c", PermissionTier::P4Credential), &SHELL_TEMPLATE),
            Err(SynthesisError::CredentialTier)
        );
        assert!(matches!(
            synthesize(&req("c", PermissionTier::P3Network), &SHELL_TEMPLATE),
            Err(SynthesisError::TierAboveCap { .. })
        ));
    }

    #[test]
    fn templates_declare_no_boundary_tools() {
        for template in [&READ_ONLY_TEMPLATE, &SCOPED_WRITE_TEMPLATE, &SHELL_TEMPLATE] {
            for tool in template.tools {
                let lowered = tool.to_ascii_lowercase();
                assert!(!lowered.contains("approval"));
                assert!(!lowered.contains("permission"));
                assert!(!lowered.contains("agents_md"));
            }
        }
    }

    #[test]
    fn prompt_hash_is_stable_and_input_sensitive() {
        let a = prompt_hash("deterministic prompt");
        let b = prompt_hash("deterministic prompt");
        let c = prompt_hash("a different prompt");
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert_ne!(a, c);
    }

    #[test]
    fn provenance_carries_hash_and_validation() {
        let report = ValidationReport {
            passed: true,
            gates: vec![("V1_schema".to_string(), true, "ok".to_string())],
        };
        let provenance = build_provenance("task-1", "template-v1", "prompt", None, report.clone());
        assert_eq!(provenance.task_id, "task-1");
        assert_eq!(provenance.prompt_hash, prompt_hash("prompt"));
        assert_eq!(provenance.validation, report);
    }
}
