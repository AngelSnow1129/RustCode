use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};

use super::capability::{
    built_in_capabilities, AgentId, CapabilityId, CapabilityMatch, CapabilityModule, CapabilityReq,
    MatchTier, TeamId,
};
use super::gap::{CapabilityGap, GapKind};
use super::manifest::{AgentSpec, PermissionTier, TeamSpec, Topology};

/// Frozen trait (01-design.md section 3): signature kept verbatim.
pub trait CapabilityRegistry {
    fn find(&self, req: &CapabilityReq) -> Vec<CapabilityMatch>;
    fn coverage(&self, reqs: &[CapabilityReq]) -> Vec<CapabilityGap>;
    fn module(&self, id: &CapabilityId) -> Option<&CapabilityModule>;
}

/// Frozen trait (01-design.md section 3): signature kept verbatim.
pub trait TeamRegistry {
    fn resolve(&self, intent: &str) -> Option<TeamSpec>;
    fn compose(&self, caps: &[CapabilityMatch]) -> TeamSpec;
    fn validate(&self, team: &TeamSpec) -> Result<(), String>;
}

fn default_agents() -> Vec<AgentSpec> {
    fn agent(id: &str, tier: PermissionTier, capabilities: &[&str]) -> AgentSpec {
        AgentSpec {
            id: id.to_string(),
            category: "built-in".to_string(),
            tier,
            capabilities: capabilities
                .iter()
                .map(|item| (*item).to_string())
                .collect(),
            tools: vec![
                "read_file".to_string(),
                "grep".to_string(),
                "glob".to_string(),
            ],
            input_artifacts: vec![],
            output_artifacts: vec![],
            success_criteria: "Declared capabilities are delivered within tier".to_string(),
        }
    }

    vec![
        agent(
            "security-auditor",
            PermissionTier::P0Read,
            &[
                "threat-model",
                "taint-trace",
                "secret-scan",
                "security-review",
            ],
        ),
        agent(
            "explorer",
            PermissionTier::P0Read,
            &["code-search", "read-file", "grep", "glob"],
        ),
        agent(
            "rust-implementer",
            PermissionTier::P1ScopedWrite,
            &["rust-async-review", "docs-write"],
        ),
        agent(
            "analyst",
            PermissionTier::P0Read,
            &[
                "design-doc",
                "perf-profile",
                "test-design",
                "debug-repro",
                "migration-compat",
                "release-check",
                "schema-validate",
                "feedback-synthesize",
            ],
        ),
        // Embeddable expert-team roles. Each stays within the synthesis ceiling:
        // CTF and reverse roles use the shell lane for local analysis only; no
        // agent declares network/credential tier or a boundary gate tool.
        agent(
            "fullstack-dev",
            PermissionTier::P1ScopedWrite,
            &[
                "fullstack-api-design",
                "fullstack-frontend",
                "fullstack-persistence",
            ],
        ),
        agent(
            "ctf-solver",
            PermissionTier::P2Shell,
            &["ctf-recon", "ctf-exploit", "ctf-crypto"],
        ),
        agent(
            "reverse-engineer",
            PermissionTier::P2Shell,
            &["reverse-static", "reverse-refactor"],
        ),
        agent("data-engineer", PermissionTier::P0Read, &["data-pipeline"]),
        // Shell-lane operator: inherits the parent's full permission (whole
        // workspace + Bash) for build/verify/install/command work. Capabilities
        // are reused from the existing catalogue; no new module is introduced.
        agent(
            "shell-operator",
            PermissionTier::P2Shell,
            &["test-design", "debug-repro", "security-review"],
        ),
    ]
}

/// Pure, in-memory registry. No I/O, no LLM, no network: every method is a
/// deterministic function of the modules and agents it was constructed with.
pub struct BuiltinCapabilityRegistry {
    modules: Vec<CapabilityModule>,
    agents: Vec<AgentSpec>,
}

impl BuiltinCapabilityRegistry {
    pub fn new() -> Self {
        Self::with_modules_and_agents(built_in_capabilities().to_vec(), default_agents())
    }

    pub fn with_modules(modules: Vec<CapabilityModule>) -> Self {
        Self {
            modules,
            agents: default_agents(),
        }
    }

    pub fn with_modules_and_agents(modules: Vec<CapabilityModule>, agents: Vec<AgentSpec>) -> Self {
        Self { modules, agents }
    }

    pub fn agents(&self) -> &[AgentSpec] {
        &self.agents
    }

    fn agents_for(&self, capability: &CapabilityId) -> Vec<AgentId> {
        self.agents
            .iter()
            .filter(|agent| agent.capabilities.contains(capability))
            .map(|agent| agent.id.clone())
            .collect()
    }

    /// Artifact-overlap score in the semantic band (0.5..=0.9). `0.0` means
    /// "no semantic relationship", which the caller treats as "no hit".
    fn semantic_score(module: &CapabilityModule, req: &CapabilityReq) -> f32 {
        if req.artifacts.is_empty() {
            return 0.0;
        }
        let id_related = module.id.contains(req.id.as_str()) || req.id.contains(module.id.as_str());
        let overlap = req
            .artifacts
            .iter()
            .filter(|artifact| {
                module.inputs.contains(*artifact) || module.outputs.contains(*artifact)
            })
            .count();
        if !id_related && overlap == 0 {
            return 0.0;
        }
        let mut score = 0.5;
        if id_related {
            score += 0.2;
        }
        if overlap > 0 {
            score += 0.3 * (overlap as f32 / req.artifacts.len() as f32).min(1.0);
        }
        score.min(0.9)
    }

    /// Greedy multi-module cover of `req.artifacts` using module outputs. A
    /// composed hit is only reported when at least two modules are needed and
    /// together cover every requested artifact; confidence stays in 0.35..=0.49,
    /// strictly below the semantic band so the three tiers never interleave.
    fn composed_matches<'a>(
        &'a self,
        req: &CapabilityReq,
    ) -> Vec<(&'a CapabilityModule, f32, MatchTier)> {
        if req.artifacts.is_empty() {
            return Vec::new();
        }
        let mut remaining: Vec<&String> = req.artifacts.iter().collect();
        let mut picked: Vec<(&CapabilityModule, usize)> = Vec::new();
        for module in &self.modules {
            let covers = module
                .outputs
                .iter()
                .filter(|output| remaining.contains(output))
                .count();
            if covers > 0 {
                remaining.retain(|artifact| !module.outputs.contains(*artifact));
                picked.push((module, covers));
            }
        }
        if !remaining.is_empty() || picked.len() < 2 {
            return Vec::new();
        }
        let total = req.artifacts.len() as f32;
        picked
            .into_iter()
            .map(|(module, covers)| {
                let confidence = (0.35 + 0.14 * (covers as f32 / total).min(1.0)).min(0.49);
                (module, confidence, MatchTier::Composed)
            })
            .collect()
    }

    /// Coverage classification bounded by the caller's granted permission tier.
    ///
    /// The frozen `CapabilityRegistry::coverage` trait signature cannot take a
    /// grant; it delegates here with `P4Credential` (no additional restriction).
    /// Callers enforcing a permission ceiling must use this method so a
    /// higher-tier capability is reported as `PermissionBlocked` instead of
    /// silently counting as covered.
    pub fn coverage_with_grant(
        &self,
        reqs: &[CapabilityReq],
        granted_tier: PermissionTier,
    ) -> Vec<CapabilityGap> {
        reqs.iter()
            .filter_map(|req| self.classify(req, granted_tier))
            .collect()
    }

    fn classify(&self, req: &CapabilityReq, granted_tier: PermissionTier) -> Option<CapabilityGap> {
        let matches = self.find(req);
        let best_match = matches
            .first()
            .map(|hit| (hit.agent.clone(), hit.confidence));
        let exact: Vec<&CapabilityMatch> = matches
            .iter()
            .filter(|hit| hit.tier == MatchTier::Exact)
            .collect();

        // Both the request's own tier requirement and the provider module's tier
        // must stay within the caller's grant: an exact id match still cannot be
        // satisfied when the grant is below that capability's tier.
        let tier_exceeds = |capability: &CapabilityId| -> bool {
            self.module(capability)
                .is_some_and(|module| module.tier > req.tier_required || module.tier > granted_tier)
        };

        let kind = if req.tier_required > granted_tier {
            GapKind::PermissionBlocked
        } else if !exact.is_empty() {
            if exact.iter().any(|hit| tier_exceeds(&hit.capability)) {
                GapKind::PermissionBlocked
            } else {
                // An exact id hit is authoritative; no gap remains.
                return None;
            }
        } else if matches.iter().any(|hit| tier_exceeds(&hit.capability)) {
            GapKind::PermissionBlocked
        } else {
            // Distinct permission bands among the candidates signal a
            // conflicting composition; a single band but only partial hits is
            // insufficient; no hit at all is missing.
            let mut bands: Vec<PermissionTier> = Vec::new();
            for hit in &matches {
                if let Some(tier) = self.module(&hit.capability).map(|module| module.tier) {
                    if !bands.contains(&tier) {
                        bands.push(tier);
                    }
                }
            }
            if bands.len() > 1 {
                GapKind::Conflicting
            } else if matches.is_empty() {
                GapKind::Missing
            } else {
                GapKind::Insufficient
            }
        };

        Some(CapabilityGap {
            req: req.clone(),
            kind,
            best_match,
        })
    }
}

impl Default for BuiltinCapabilityRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityRegistry for BuiltinCapabilityRegistry {
    /// Ranked hits: exact (confidence 1.0) > semantic (0.5..=0.9) >
    /// composed (0.35..=0.49). Within a tier, higher confidence comes first.
    fn find(&self, req: &CapabilityReq) -> Vec<CapabilityMatch> {
        let mut exact: Vec<(&CapabilityModule, f32, MatchTier)> = Vec::new();
        let mut semantic: Vec<(&CapabilityModule, f32, MatchTier)> = Vec::new();
        for module in &self.modules {
            if module.id == req.id {
                exact.push((module, 1.0, MatchTier::Exact));
                continue;
            }
            let score = Self::semantic_score(module, req);
            if score > 0.0 {
                semantic.push((module, score, MatchTier::Semantic));
            }
        }
        let mut composed = self.composed_matches(req);
        exact.sort_by(|a, b| b.1.total_cmp(&a.1));
        semantic.sort_by(|a, b| b.1.total_cmp(&a.1));
        composed.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut matches = Vec::new();
        for (module, confidence, tier) in exact.into_iter().chain(semantic).chain(composed) {
            let owners = self.agents_for(&module.id);
            if owners.is_empty() {
                // Preserve a stable, non-empty provider id instead of a noop
                // handle: the module itself is the logical provider.
                matches.push(CapabilityMatch::new(
                    module.id.clone(),
                    module.id.clone(),
                    confidence,
                    tier,
                ));
            } else {
                for owner in owners {
                    matches.push(CapabilityMatch::new(
                        module.id.clone(),
                        owner,
                        confidence,
                        tier,
                    ));
                }
            }
        }
        matches
    }

    fn coverage(&self, reqs: &[CapabilityReq]) -> Vec<CapabilityGap> {
        self.coverage_with_grant(reqs, PermissionTier::P4Credential)
    }

    fn module(&self, id: &CapabilityId) -> Option<&CapabilityModule> {
        self.modules.iter().find(|module| &module.id == id)
    }
}

type TeamTemplate<'a> = (
    &'a str,
    &'a [&'a str],
    &'a [&'a str],
    &'a [&'a str],
    Topology,
);

// (team id, intent keywords, roles, registered capability ids, topology).
// Fixed order is the deterministic tie-break when an intent matches several
// templates; no clock, randomness, I/O or candidate-controlled id is consulted.
// Embeddable expert teams (full-stack / CTF / reverse / data) come FIRST with
// specific keywords so a broad generic term like "design" cannot shadow them;
// the generic lanes below stay reachable for their own intents.
const TEAM_TEMPLATES: &[TeamTemplate<'static>] = &[
    (
        "team-fullstack",
        &[
            "fullstack",
            "full-stack",
            "frontend",
            "backend",
            "web app",
            "全栈",
            "前端",
            "后端",
        ],
        &["fullstack-dev", "analyst"],
        &[
            "fullstack-api-design",
            "fullstack-frontend",
            "fullstack-persistence",
            "test-design",
        ],
        Topology::Pipeline,
    ),
    (
        "team-ctf",
        &["ctf", "capture the flag", "exploit", "pwn", "解题", "夺旗"],
        &["ctf-solver", "analyst"],
        &["ctf-recon", "ctf-exploit", "ctf-crypto"],
        Topology::Pipeline,
    ),
    (
        "team-reverse",
        &["reverse", "binary", "decompil", "逆向", "反编译", "二进制"],
        &["reverse-engineer", "rust-implementer"],
        &["reverse-static", "reverse-refactor"],
        Topology::Pipeline,
    ),
    (
        "team-data",
        &[
            "data pipeline",
            "etl",
            "data engineer",
            "ingest",
            "数据",
            "管道",
        ],
        &["data-engineer", "analyst"],
        &["data-pipeline", "schema-validate"],
        Topology::Pipeline,
    ),
    (
        "team-security-review",
        &[
            "security", "audit", "threat", "taint", "secret", "安全", "审计", "渗透",
        ],
        &["security-auditor", "analyst"],
        &[
            "threat-model",
            "taint-trace",
            "secret-scan",
            "security-review",
        ],
        Topology::Pipeline,
    ),
    (
        "team-code-explore",
        &[
            "explore", "search", "locate", "find", "搜索", "查找", "探索",
        ],
        &["explorer"],
        &["code-search", "read-file", "grep", "glob"],
        Topology::Fanout,
    ),
    (
        "team-rust-delivery",
        &["rust", "implement", "fix", "实现", "修复", "重构"],
        &["rust-implementer", "analyst"],
        &["rust-async-review", "docs-write", "test-design"],
        Topology::Pipeline,
    ),
    (
        "team-analysis",
        &[
            "analyz", "analysis", "design", "review", "doc", "perf", "debug", "分析", "设计",
            "性能",
        ],
        &["analyst"],
        &["design-doc", "perf-profile", "test-design", "debug-repro"],
        Topology::Blackboard,
    ),
    // Shell-lane teams: command execution, build verification and install
    // scripting. Roles/gates reuse already-registered ids so `validate` passes.
    (
        "team-build-verify",
        &["build", "verify", "compile", "构建", "编译", "验证"],
        &["shell-operator", "analyst"],
        &["test-design", "debug-repro"],
        Topology::Pipeline,
    ),
    (
        "team-install-ops",
        &["install", "termux", "android", "安装", "脚本", "部署"],
        &["shell-operator", "analyst"],
        &["debug-repro", "test-design"],
        Topology::Pipeline,
    ),
    (
        "team-shell-ops",
        &["shell", "command", "cli", "命令行", "运维"],
        &["shell-operator"],
        &["debug-repro"],
        Topology::Pipeline,
    ),
];

fn build_team(template: &TeamTemplate<'_>) -> TeamSpec {
    let (id, _, roles, gates, topology) = *template;
    TeamSpec {
        id: id.to_string(),
        roles: roles.iter().map(|role| (*role).to_string()).collect(),
        topology,
        gates: gates.iter().map(|gate| (*gate).to_string()).collect(),
    }
}

fn composed_team_id(roles: &BTreeSet<String>, gates: &BTreeSet<String>) -> TeamId {
    let mut hasher = DefaultHasher::new();
    for role in roles {
        role.hash(&mut hasher);
    }
    for gate in gates {
        gate.hash(&mut hasher);
    }
    format!("composed-team-{:016x}", hasher.finish())
}

/// Deterministic team-template registry. `TeamSpec.gates` carries the required
/// registered capability ids because the frozen `TeamSpec` has no separate
/// capability field; the missing `scope` field is a known limitation and is not
/// validated here.
pub struct BuiltinTeamRegistry {
    capabilities: BuiltinCapabilityRegistry,
}

impl BuiltinTeamRegistry {
    pub fn new() -> Self {
        Self::with_capabilities(BuiltinCapabilityRegistry::new())
    }

    pub fn with_capabilities(capabilities: BuiltinCapabilityRegistry) -> Self {
        Self { capabilities }
    }

    pub fn capabilities(&self) -> &BuiltinCapabilityRegistry {
        &self.capabilities
    }
}

impl Default for BuiltinTeamRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamRegistry for BuiltinTeamRegistry {
    /// First matching template in `TEAM_TEMPLATES` wins; blank and unknown
    /// intents resolve to `None` rather than a synthetic fallback team.
    fn resolve(&self, intent: &str) -> Option<TeamSpec> {
        if intent.trim().is_empty() {
            return None;
        }
        let lowered = intent.to_ascii_lowercase();
        TEAM_TEMPLATES
            .iter()
            .find(|(_, keywords, _, _, _)| keywords.iter().any(|key| lowered.contains(*key)))
            .map(build_team)
    }

    /// Roles and capability gates are the sorted unique providers/ids present
    /// in the matches. An empty match set yields an empty invalid `TeamSpec`,
    /// which `validate` rejects explicitly (no silent fallback).
    fn compose(&self, caps: &[CapabilityMatch]) -> TeamSpec {
        let roles: BTreeSet<String> = caps
            .iter()
            .map(|hit| hit.agent.trim().to_string())
            .collect();
        let gates: BTreeSet<String> = caps
            .iter()
            .map(|hit| hit.capability.trim().to_string())
            .collect();
        let id = composed_team_id(&roles, &gates);
        let topology = if roles.len() > 1 {
            Topology::Fanout
        } else {
            Topology::Pipeline
        };
        TeamSpec {
            id,
            roles: roles.into_iter().collect(),
            topology,
            gates: gates.into_iter().collect(),
        }
    }

    /// Internal consistency only: non-empty unique roles, a legal topology,
    /// registered capability ids, and no blank/unregistered role providers.
    fn validate(&self, team: &TeamSpec) -> Result<(), String> {
        if team.id.trim().is_empty() {
            return Err("team id must not be blank".to_string());
        }
        if team.roles.is_empty() {
            return Err("team roles must not be empty".to_string());
        }
        let mut seen_roles: BTreeSet<&str> = BTreeSet::new();
        for role in &team.roles {
            let role = role.trim();
            if role.is_empty() {
                return Err("team role must not be blank".to_string());
            }
            if !seen_roles.insert(role) {
                return Err("team role must be unique".to_string());
            }
            let id = role.to_string();
            let agent = self
                .capabilities
                .agents()
                .iter()
                .find(|candidate| candidate.id == id);
            let registered = agent.is_some() || self.capabilities.module(&id).is_some();
            if !registered {
                return Err("team role is not registered".to_string());
            }
            if let Some(agent) = agent {
                for capability in &agent.capabilities {
                    if self.capabilities.module(capability).is_none() {
                        return Err("agent capability id is not registered".to_string());
                    }
                }
            }
        }

        if !matches!(
            team.topology.as_str().parse::<Topology>(),
            Ok(parsed) if parsed == team.topology
        ) {
            return Err("team topology is invalid".to_string());
        }

        if team.gates.is_empty() {
            return Err("team capability gates must not be empty".to_string());
        }
        let mut seen_gates: BTreeSet<&str> = BTreeSet::new();
        for gate in &team.gates {
            let gate = gate.trim();
            if gate.is_empty() {
                return Err("team capability gate must not be blank".to_string());
            }
            if !seen_gates.insert(gate) {
                return Err("team capability gate must be unique".to_string());
            }
            let id = gate.to_string();
            if self.capabilities.module(&id).is_none() {
                return Err("team capability id is not registered".to_string());
            }
        }

        // TeamSpec has no `scope` field in the frozen design; scope-overlap
        // validation is deliberately out of scope and documented as a known
        // limitation (R1-A handoff).
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agency::manifest::{CapabilitySource, ModelTier};

    fn test_module(
        id: &str,
        tier: PermissionTier,
        inputs: &[&str],
        outputs: &[&str],
    ) -> CapabilityModule {
        CapabilityModule {
            id: id.to_string(),
            inputs: inputs.iter().map(|item| (*item).to_string()).collect(),
            outputs: outputs.iter().map(|item| (*item).to_string()).collect(),
            tools: vec!["read_file".to_string()],
            tier,
            model_tier: ModelTier::Cheap,
            preconditions: vec![],
            success_criteria: "test module".to_string(),
            cost_hint: 1,
            source: CapabilitySource::BuiltIn,
        }
    }

    #[test]
    fn find_orders_exact_then_semantic_then_composed() {
        let registry = BuiltinCapabilityRegistry::new();
        let req = CapabilityReq::new(
            "threat-model",
            PermissionTier::P0Read,
            &["threat-list", "review", "docs"],
        );
        let hits = registry.find(&req);
        assert!(hits.iter().any(|hit| hit.tier == MatchTier::Exact));
        assert!(hits.iter().any(|hit| hit.tier == MatchTier::Semantic));
        assert!(hits.iter().any(|hit| hit.tier == MatchTier::Composed));

        let rank = |tier: MatchTier| match tier {
            MatchTier::Exact => 2,
            MatchTier::Semantic => 1,
            MatchTier::Composed => 0,
        };
        for pair in hits.windows(2) {
            assert!(rank(pair[0].tier) >= rank(pair[1].tier));
            if pair[0].tier == pair[1].tier {
                assert!(pair[0].confidence >= pair[1].confidence);
            }
        }
        assert!(hits
            .iter()
            .all(|hit| hit.confidence > 0.0 && hit.confidence <= 1.0));
    }

    #[test]
    fn find_exact_hit_uses_declaring_agent() {
        let registry = BuiltinCapabilityRegistry::new();
        let req = CapabilityReq::new("threat-model", PermissionTier::P0Read, &[]);
        let hits = registry.find(&req);
        assert!(hits
            .iter()
            .any(|hit| hit.tier == MatchTier::Exact && hit.agent == "security-auditor"));
    }

    #[test]
    fn module_lookup_is_pure() {
        let registry = BuiltinCapabilityRegistry::new();
        let id = "secret-scan".to_string();
        let module = registry.module(&id).unwrap();
        assert_eq!(module.outputs, vec!["secret-findings".to_string()]);
        assert!(registry.module(&"missing".to_string()).is_none());
    }

    #[test]
    fn coverage_classifies_all_four_gap_kinds() {
        // Missing: empty registry yields no hit at all.
        let empty = BuiltinCapabilityRegistry::with_modules_and_agents(vec![], vec![]);
        let req = CapabilityReq::new("anything", PermissionTier::P0Read, &["x"]);
        let gaps = empty.coverage(&[req]);
        assert!(matches!(gaps[0].kind, GapKind::Missing));
        assert!(gaps[0].best_match.is_none());

        // Insufficient: one semantic hit, no exact id hit, tier is fine.
        let partial = BuiltinCapabilityRegistry::with_modules_and_agents(
            vec![test_module("other", PermissionTier::P0Read, &[], &["x"])],
            vec![],
        );
        let req = CapabilityReq::new("wanted", PermissionTier::P0Read, &["x"]);
        let gaps = partial.coverage(&[req]);
        assert!(matches!(gaps[0].kind, GapKind::Insufficient));
        assert!(gaps[0].best_match.is_some());

        // PermissionBlocked: exact module exceeds the requested tier.
        let blocked = BuiltinCapabilityRegistry::with_modules_and_agents(
            vec![test_module(
                "wanted",
                PermissionTier::P2Shell,
                &["x"],
                &["y"],
            )],
            vec![],
        );
        let req = CapabilityReq::new("wanted", PermissionTier::P0Read, &["x"]);
        let gaps = blocked.coverage(&[req]);
        assert!(matches!(gaps[0].kind, GapKind::PermissionBlocked));

        // Conflicting: candidates span two permission bands, none blocked.
        let conflicting = BuiltinCapabilityRegistry::with_modules_and_agents(
            vec![
                test_module("alpha", PermissionTier::P0Read, &[], &["x"]),
                test_module("beta", PermissionTier::P2Shell, &[], &["y"]),
            ],
            vec![],
        );
        let req = CapabilityReq::new("wanted", PermissionTier::P2Shell, &["x", "y"]);
        let gaps = conflicting.coverage(&[req]);
        assert!(matches!(gaps[0].kind, GapKind::Conflicting));
    }

    #[test]
    fn coverage_omits_fully_covered_requirements() {
        let registry = BuiltinCapabilityRegistry::new();
        let req = CapabilityReq::new("threat-model", PermissionTier::P0Read, &[]);
        assert!(registry.coverage(&[req]).is_empty());
    }

    #[test]
    fn coverage_with_grant_reports_over_grant_capabilities_as_blocked() {
        let registry = BuiltinCapabilityRegistry::new();
        let reqs = vec![CapabilityReq::new(
            "ctf-exploit",
            PermissionTier::P2Shell,
            &[],
        )];
        // The frozen trait method has no grant and keeps the old semantics.
        assert!(registry.coverage(&reqs).is_empty());
        // Under a P0 grant the same exact match is permission-blocked.
        let gaps = registry.coverage_with_grant(&reqs, PermissionTier::P0Read);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].kind, GapKind::PermissionBlocked);
        assert_eq!(gaps[0].req.id, "ctf-exploit");
        assert!(gaps[0].best_match.is_some());
        // Under P2 the capability is covered.
        assert!(registry
            .coverage_with_grant(&reqs, PermissionTier::P2Shell)
            .is_empty());
    }

    #[test]
    fn coverage_with_grant_blocks_exact_match_when_request_exceeds_grant() {
        let registry = BuiltinCapabilityRegistry::with_modules_and_agents(
            vec![test_module("wanted", PermissionTier::P0Read, &[], &[])],
            vec![],
        );
        let reqs = vec![CapabilityReq::new("wanted", PermissionTier::P2Shell, &[])];
        let gaps = registry.coverage_with_grant(&reqs, PermissionTier::P0Read);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].kind, GapKind::PermissionBlocked);
    }

    #[test]
    fn team_resolve_is_deterministic_and_fail_closed_for_unknown_intents() {
        let registry = BuiltinTeamRegistry::new();
        let first = registry.resolve("Security audit for threats").unwrap();
        let second = registry.resolve("Security audit for threats").unwrap();
        assert_eq!(first, second);
        assert_eq!(first.id, "team-security-review");
        assert!(registry.resolve("   ").is_none());
        assert!(registry.resolve("zzz-unknown-intent").is_none());
    }

    #[test]
    fn team_compose_is_deterministic_from_capability_matches() {
        let registry = BuiltinTeamRegistry::new();
        let caps = vec![
            CapabilityMatch::new(
                "threat-model".to_string(),
                "security-auditor".to_string(),
                1.0,
                MatchTier::Exact,
            ),
            CapabilityMatch::new(
                "taint-trace".to_string(),
                "security-auditor".to_string(),
                0.8,
                MatchTier::Semantic,
            ),
            CapabilityMatch::new(
                "test-design".to_string(),
                "analyst".to_string(),
                0.6,
                MatchTier::Composed,
            ),
        ];
        let composed = registry.compose(&caps);
        assert_eq!(composed, registry.compose(&caps));
        assert_eq!(
            composed.roles,
            vec!["analyst".to_string(), "security-auditor".to_string()]
        );
        assert_eq!(
            composed.gates,
            vec![
                "taint-trace".to_string(),
                "test-design".to_string(),
                "threat-model".to_string(),
            ]
        );
        assert_eq!(composed.topology, Topology::Fanout);
        assert!(registry.validate(&composed).is_ok());
        // No matches is an explicit invalid team; validate rejects it instead
        // of returning a plausible-looking fallback.
        assert!(registry.validate(&registry.compose(&[])).is_err());
    }

    #[test]
    fn team_validate_checks_roles_topology_and_registered_capability_ids() {
        let registry = BuiltinTeamRegistry::new();
        let team = registry.resolve("explore code").unwrap();

        for topology in [Topology::Pipeline, Topology::Fanout, Topology::Blackboard] {
            let mut variant = team.clone();
            variant.topology = topology;
            assert!(registry.validate(&variant).is_ok());
        }

        let mut bad = team.clone();
        bad.roles.clear();
        assert_eq!(
            registry.validate(&bad),
            Err("team roles must not be empty".to_string())
        );

        let mut bad = team.clone();
        bad.roles.push("explorer".to_string());
        assert_eq!(
            registry.validate(&bad),
            Err("team role must be unique".to_string())
        );

        let mut bad = team.clone();
        bad.roles[0] = "ghost-agent".to_string();
        assert_eq!(
            registry.validate(&bad),
            Err("team role is not registered".to_string())
        );

        let mut bad = team;
        bad.gates[0] = "ghost-cap".to_string();
        assert_eq!(
            registry.validate(&bad),
            Err("team capability id is not registered".to_string())
        );
    }

    #[test]
    fn embeddable_expert_teams_resolve_and_validate() {
        let registry = BuiltinTeamRegistry::new();
        // (intent, expected team id) -- full-stack, CTF, reverse, data lanes
        // plus the new shell-lane teams. Every template must validate: its
        // roles/gates reference already-registered ids.
        for (intent, expected) in [
            ("build a fullstack web app", "team-fullstack"),
            ("solve this ctf challenge", "team-ctf"),
            ("reverse the binary", "team-reverse"),
            ("design an etl data pipeline", "team-data"),
            ("build and verify the release", "team-build-verify"),
            ("install termux scripts", "team-install-ops"),
            ("run shell commands", "team-shell-ops"),
            ("全栈开发 web 应用", "team-fullstack"),
            ("逆向 反编译 二进制", "team-reverse"),
        ] {
            let team = registry
                .resolve(intent)
                .unwrap_or_else(|| panic!("no team for intent: {intent}"));
            assert_eq!(team.id, expected);
            assert!(
                registry.validate(&team).is_ok(),
                "team failed validation: {expected}"
            );
        }
    }
}
