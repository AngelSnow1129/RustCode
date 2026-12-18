//! Agency orchestration support: pure data types and pure functions.
//!
//! This module is intentionally free of runtime-lifecycle, I/O, LLM and network
//! dependencies. `manifest` owns the YAML v1 schema, `capability` owns the
//! built-in capability catalog, and `registry` provides tiered matching plus
//! coverage classification. The `gap` / `synthesize` / `validation` modules are
//! owned by a sibling task (T3); they are declared here because `mod.rs` is the
//! single module root and that task is not allowed to edit it.

pub mod capability;
pub mod manifest;
pub mod registry;

// Declared for T3; its files are added by code-implementer-B before the single
// workspace build. Kept as plain module declarations (no re-export) so T2 does
// not hard-code the sibling task's item names.
pub mod gap;
pub mod synthesize;
pub mod validation;

pub use capability::{
    built_in_capabilities, capability_by_id, AgentId, CapabilityId, CapabilityMatch,
    CapabilityModule, CapabilityReq, MatchTier, TeamId,
};
pub use gap::{choose_strategy, CapabilityGap, CoverageReport, GapKind, Strategy};
pub use manifest::{
    agent_spec_from_yaml, agent_spec_to_yaml, team_spec_from_yaml, team_spec_to_yaml, AgentSpec,
    CapabilitySource, ModelTier, PermissionTier, TeamSpec, Topology,
};
pub use registry::{
    BuiltinCapabilityRegistry, BuiltinTeamRegistry, CapabilityRegistry, TeamRegistry,
};

fn parse_agency_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|raw| matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "on"))
}

/// M3 gate for the agency surface. Reads only `RUSTCODE_AGENCY` from the
/// process environment; no config file is read and no runtime is initialized.
/// Only `1` / `true` / `on` (case-insensitive) enable it; unset, empty and all
/// other values default to `false`.
pub fn agency_enabled() -> bool {
    let raw = std::env::var("RUSTCODE_AGENCY").ok();
    parse_agency_enabled(raw.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_roots_and_reexports_are_consistent() {
        let id: CapabilityId = "threat-model".to_string();
        assert!(capability_by_id(&id).is_some());
        assert!(PermissionTier::P0Read < PermissionTier::P4Credential);
        let registry = BuiltinCapabilityRegistry::new();
        assert!(registry.module(&id).is_some());
        let _: AgentId = "security-auditor".to_string();
        let _: TeamId = "team-1".to_string();
        let _: MatchTier = MatchTier::Exact;
        let team_registry = BuiltinTeamRegistry::new();
        let teams: &dyn TeamRegistry = &team_registry;
        assert!(teams.resolve("security audit").is_some());
    }

    #[test]
    fn agency_enabled_parser_accepts_only_documented_values() {
        assert!(parse_agency_enabled(Some("1")));
        assert!(parse_agency_enabled(Some("TRUE")));
        assert!(parse_agency_enabled(Some("On")));
        assert!(!parse_agency_enabled(Some("0")));
        assert!(!parse_agency_enabled(Some("yes")));
        assert!(!parse_agency_enabled(Some(" true ")));
        assert!(!parse_agency_enabled(Some("")));
        assert!(!parse_agency_enabled(None));
    }
}
