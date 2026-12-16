use super::capability::{AgentId, CapabilityId, TeamId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Frozen enums (01-design.md section 2). Variant names and derived traits are
// kept byte-for-byte as frozen; YAML spelling for PermissionTier is the PascalCase
// variant name itself, matching the manifest v1 example.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PermissionTier {
    P0Read,
    P1ScopedWrite,
    P2Shell,
    P3Network,
    P4Credential,
}

impl PermissionTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P0Read => "P0Read",
            Self::P1ScopedWrite => "P1ScopedWrite",
            Self::P2Shell => "P2Shell",
            Self::P3Network => "P3Network",
            Self::P4Credential => "P4Credential",
        }
    }
}

impl FromStr for PermissionTier {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "P0Read" => Ok(Self::P0Read),
            "P1ScopedWrite" => Ok(Self::P1ScopedWrite),
            "P2Shell" => Ok(Self::P2Shell),
            "P3Network" => Ok(Self::P3Network),
            "P4Credential" => Ok(Self::P4Credential),
            other => Err(format!("unknown permission tier: {other:?}")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    Pipeline,
    Fanout,
    Blackboard,
}

impl Topology {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pipeline => "pipeline",
            Self::Fanout => "fanout",
            Self::Blackboard => "blackboard",
        }
    }
}

impl FromStr for Topology {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pipeline" | "Pipeline" => Ok(Self::Pipeline),
            "fanout" | "Fanout" => Ok(Self::Fanout),
            "blackboard" | "Blackboard" => Ok(Self::Blackboard),
            other => Err(format!("unknown topology: {other:?}")),
        }
    }
}

/// Model capability band for a built-in module. Variant set is not frozen by
/// 01-design.md; see T2 handoff "contract risks".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Cheap,
    Balanced,
    Capable,
    Reasoning,
}

impl ModelTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cheap => "cheap",
            Self::Balanced => "balanced",
            Self::Capable => "capable",
            Self::Reasoning => "reasoning",
        }
    }
}

impl FromStr for ModelTier {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "cheap" | "Cheap" => Ok(Self::Cheap),
            "balanced" | "Balanced" => Ok(Self::Balanced),
            "capable" | "Capable" => Ok(Self::Capable),
            "reasoning" | "Reasoning" => Ok(Self::Reasoning),
            other => Err(format!("unknown model tier: {other:?}")),
        }
    }
}

/// Origin of a capability module. Variant set is not frozen by 01-design.md;
/// see T2 handoff "contract risks".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    BuiltIn,
    Manifest,
    Generated,
}

impl CapabilitySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuiltIn => "built_in",
            Self::Manifest => "manifest",
            Self::Generated => "generated",
        }
    }
}

impl FromStr for CapabilitySource {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "built_in" | "BuiltIn" => Ok(Self::BuiltIn),
            "manifest" | "Manifest" => Ok(Self::Manifest),
            "generated" | "Generated" => Ok(Self::Generated),
            other => Err(format!("unknown capability source: {other:?}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Frozen structs. Rust field names are unchanged; only the serde wire name for
// `tier` is mapped to the v1 manifest key `permission_tier`.
// `deny_unknown_fields` makes JSON deserialization fail-closed too (the YAML
// reader below independently rejects unknown keys).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub id: AgentId,
    pub category: String,
    #[serde(rename = "permission_tier")]
    pub tier: PermissionTier,
    pub capabilities: Vec<CapabilityId>,
    pub tools: Vec<String>,
    pub input_artifacts: Vec<String>,
    pub output_artifacts: Vec<String>,
    pub success_criteria: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamSpec {
    pub id: TeamId,
    pub roles: Vec<AgentId>,
    pub topology: Topology,
    pub gates: Vec<String>,
}

impl AgentSpec {
    /// Parse a manifest v1 YAML document. Fail-closed: unknown keys, duplicate
    /// keys, missing required keys and invalid enum values are all rejected.
    pub fn from_yaml(raw: &str) -> Result<Self, String> {
        let mut map = parse_mapping(raw)?;
        let spec = Self {
            id: take_string(&mut map, "id")?,
            category: take_string(&mut map, "category")?,
            tier: take_enum(&mut map, "permission_tier")?,
            capabilities: take_sequence(&mut map, "capabilities")?,
            tools: take_sequence(&mut map, "tools")?,
            input_artifacts: take_sequence(&mut map, "input_artifacts")?,
            output_artifacts: take_sequence(&mut map, "output_artifacts")?,
            success_criteria: take_string(&mut map, "success_criteria")?,
        };
        reject_unknown(&map)?;
        Ok(spec)
    }

    /// Emit a deterministic manifest v1 YAML document (fixed field order).
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("id: {}\n", escape_scalar(&self.id)));
        out.push_str(&format!("category: {}\n", escape_scalar(&self.category)));
        out.push_str(&format!("permission_tier: {}\n", self.tier.as_str()));
        out.push_str(&format!(
            "capabilities: {}\n",
            join_sequence(&self.capabilities)
        ));
        out.push_str(&format!("tools: {}\n", join_sequence(&self.tools)));
        out.push_str(&format!(
            "input_artifacts: {}\n",
            join_sequence(&self.input_artifacts)
        ));
        out.push_str(&format!(
            "output_artifacts: {}\n",
            join_sequence(&self.output_artifacts)
        ));
        out.push_str(&format!(
            "success_criteria: {}\n",
            escape_scalar(&self.success_criteria)
        ));
        out
    }
}

impl TeamSpec {
    /// Parse a team spec from the same minimal YAML subset used by `AgentSpec`.
    pub fn from_yaml(raw: &str) -> Result<Self, String> {
        let mut map = parse_mapping(raw)?;
        let spec = Self {
            id: take_string(&mut map, "id")?,
            roles: take_sequence(&mut map, "roles")?,
            topology: take_enum(&mut map, "topology")?,
            gates: take_sequence(&mut map, "gates")?,
        };
        reject_unknown(&map)?;
        Ok(spec)
    }

    /// Emit a deterministic team spec YAML document (fixed field order).
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("id: {}\n", escape_scalar(&self.id)));
        out.push_str(&format!("roles: {}\n", join_sequence(&self.roles)));
        out.push_str(&format!("topology: {}\n", self.topology.as_str()));
        out.push_str(&format!("gates: {}\n", join_sequence(&self.gates)));
        out
    }
}

pub fn agent_spec_from_yaml(raw: &str) -> Result<AgentSpec, String> {
    AgentSpec::from_yaml(raw)
}

pub fn agent_spec_to_yaml(spec: &AgentSpec) -> String {
    spec.to_yaml()
}

pub fn team_spec_from_yaml(raw: &str) -> Result<TeamSpec, String> {
    TeamSpec::from_yaml(raw)
}

pub fn team_spec_to_yaml(spec: &TeamSpec) -> String {
    spec.to_yaml()
}

// ---------------------------------------------------------------------------
// Minimal YAML reader/writer for the v1 schema. Deliberately scoped to:
//   * top-level `key: value` mappings
//   * plain scalars and quoted scalars ("..." / '...')
//   * inline sequences `[a, b, c]`
// Blank lines and whole-line `#` comments are ignored. No external dependency
// is added (the crate has no YAML library). Anything outside this subset is a
// hard error, never a silent skip.
// ---------------------------------------------------------------------------

fn parse_mapping(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for (index, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, value) = split_key_value(trimmed).ok_or_else(|| {
            format!(
                "line {}: expected 'key: value', got {:?}",
                index + 1,
                trimmed
            )
        })?;
        if key.is_empty() {
            return Err(format!("line {}: empty key", index + 1));
        }
        if map.insert(key.to_string(), value.to_string()).is_some() {
            return Err(format!("line {}: duplicate key {:?}", index + 1, key));
        }
    }
    Ok(map)
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut iter = line.char_indices().peekable();
    while let Some((at, ch)) = iter.next() {
        if ch == ':' {
            match iter.peek() {
                Some((_, next)) if next.is_whitespace() => {
                    return Some((&line[..at], line[at + 1..].trim()));
                }
                None => return Some((&line[..at], "")),
                // A colon inside an unquoted value without following whitespace
                // (e.g. `file:line`) is not a mapping separator; keep scanning.
                _ => {}
            }
        }
    }
    None
}

fn parse_scalar(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if let Some(inner) = value.strip_prefix('"') {
        let inner = inner
            .strip_suffix('"')
            .ok_or_else(|| format!("unterminated double-quoted scalar: {raw:?}"))?;
        let mut out = String::new();
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => return Err(format!("unsupported escape \\{other} in scalar")),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            return Err(format!("trailing backslash in scalar: {raw:?}"));
        }
        Ok(out)
    } else if let Some(inner) = value.strip_prefix('\'') {
        let inner = inner
            .strip_suffix('\'')
            .ok_or_else(|| format!("unterminated single-quoted scalar: {raw:?}"))?;
        Ok(inner.replace("''", "'"))
    } else {
        if value.starts_with('[') || value.ends_with(']') {
            return Err(format!("bare sequence marker in scalar: {raw:?}"));
        }
        Ok(value.to_string())
    }
}

fn parse_sequence(raw: &str) -> Result<Vec<String>, String> {
    let value = raw.trim();
    let inner = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(|| format!("expected inline sequence [..], got {raw:?}"))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push('\\');
            current.push(ch);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                current.push(ch);
                if q == '"' && ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' => {
                    items.push(parse_scalar(&current)?);
                    current.clear();
                }
                other => current.push(other),
            },
        }
    }
    if quote.is_some() {
        return Err(format!("unterminated quote in sequence: {raw:?}"));
    }
    if escaped {
        return Err(format!("trailing backslash in sequence: {raw:?}"));
    }
    if !current.trim().is_empty() {
        items.push(parse_scalar(&current)?);
    }
    Ok(items)
}

fn escape_scalar(s: &str) -> String {
    let needs_quote = s.is_empty()
        || s.trim() != s
        || s.contains([',', '[', ']', '{', '}', '#', '"', '\\', '\n', '\r', '\t'])
        || s.contains(": ")
        || matches!(s, "null" | "true" | "false" | "~");
    if !needs_quote {
        return s.to_string();
    }
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn join_sequence(items: &[String]) -> String {
    let joined = items
        .iter()
        .map(|item| escape_scalar(item))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{joined}]")
}

fn take_string(map: &mut BTreeMap<String, String>, key: &str) -> Result<String, String> {
    let raw = map
        .remove(key)
        .ok_or_else(|| format!("missing required field: {key}"))?;
    parse_scalar(&raw)
}

fn take_sequence(map: &mut BTreeMap<String, String>, key: &str) -> Result<Vec<String>, String> {
    let raw = map
        .remove(key)
        .ok_or_else(|| format!("missing required field: {key}"))?;
    parse_sequence(&raw)
}

fn take_enum<T>(map: &mut BTreeMap<String, String>, key: &str) -> Result<T, String>
where
    T: FromStr<Err = String>,
{
    let raw = map
        .remove(key)
        .ok_or_else(|| format!("missing required field: {key}"))?;
    let scalar = parse_scalar(&raw)?;
    T::from_str(&scalar)
}

fn reject_unknown(map: &BTreeMap<String, String>) -> Result<(), String> {
    match map.keys().next() {
        Some(key) => Err(format!("unknown manifest field: {key}")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
id: security-auditor
category: security
permission_tier: P0Read
capabilities: [threat-model, taint-trace, secret-scan]
tools: [read_file, grep, glob]
input_artifacts: [design]
output_artifacts: [review]
success_criteria: 所有 high 问题带 file:line 与可复现路径
";

    fn sample_spec() -> AgentSpec {
        AgentSpec {
            id: "security-auditor".to_string(),
            category: "security".to_string(),
            tier: PermissionTier::P0Read,
            capabilities: vec![
                "threat-model".to_string(),
                "taint-trace".to_string(),
                "secret-scan".to_string(),
            ],
            tools: vec![
                "read_file".to_string(),
                "grep".to_string(),
                "glob".to_string(),
            ],
            input_artifacts: vec!["design".to_string()],
            output_artifacts: vec!["review".to_string()],
            success_criteria: "所有 high 问题带 file:line 与可复现路径".to_string(),
        }
    }

    #[test]
    fn agent_manifest_round_trips_and_parses_design_sample() {
        let parsed = AgentSpec::from_yaml(SAMPLE).unwrap();
        assert_eq!(parsed, sample_spec());
        let emitted = parsed.to_yaml();
        assert_eq!(AgentSpec::from_yaml(&emitted).unwrap(), sample_spec());
        assert_eq!(
            agent_spec_from_yaml(&agent_spec_to_yaml(&parsed)).unwrap(),
            parsed
        );
    }

    #[test]
    fn agent_manifest_rejects_invalid_tier_unknown_and_missing_fields() {
        let bad_tier = SAMPLE.replace("P0Read", "P9Bogus");
        let err = AgentSpec::from_yaml(&bad_tier).unwrap_err();
        assert!(err.contains("permission tier"), "{err}");

        let unknown = format!("{SAMPLE}surprise_field: yes\n");
        let err = AgentSpec::from_yaml(&unknown).unwrap_err();
        assert!(err.contains("unknown manifest field"), "{err}");

        let missing = SAMPLE.replace(
            "success_criteria: 所有 high 问题带 file:line 与可复现路径\n",
            "",
        );
        let err = AgentSpec::from_yaml(&missing).unwrap_err();
        assert!(err.contains("missing required field"), "{err}");

        let duplicate = format!("{SAMPLE}category: duplicate\n");
        assert!(AgentSpec::from_yaml(&duplicate)
            .unwrap_err()
            .contains("duplicate key"));
    }

    #[test]
    fn team_manifest_round_trips_with_all_topologies() {
        for (topology, spelled) in [
            (Topology::Pipeline, "pipeline"),
            (Topology::Fanout, "fanout"),
            (Topology::Blackboard, "blackboard"),
        ] {
            let team = TeamSpec {
                id: "audit-team".to_string(),
                roles: vec!["planner".to_string(), "auditor".to_string()],
                topology,
                gates: vec!["v1-schema".to_string(), "v2-tier".to_string()],
            };
            let yaml = team_spec_to_yaml(&team);
            assert!(yaml.contains(&format!("topology: {spelled}")));
            assert_eq!(team_spec_from_yaml(&yaml).unwrap(), team);
        }
        let err =
            TeamSpec::from_yaml("id: t\nroles: [a]\ntopology: mesh\ngates: []\n").unwrap_err();
        assert!(err.contains("unknown topology"), "{err}");
    }

    #[test]
    fn quoted_values_with_commas_round_trip() {
        let spec = AgentSpec {
            success_criteria: "a, b [draft]: ok".to_string(),
            tools: vec!["a, b".to_string()],
            ..sample_spec()
        };
        let emitted = spec.to_yaml();
        assert!(emitted.contains("\"a, b [draft]: ok\""));
        assert_eq!(AgentSpec::from_yaml(&emitted).unwrap(), spec);
    }

    #[test]
    fn json_deserialization_also_denies_unknown_fields() {
        let json = r#"{"id":"x","category":"c","permission_tier":"P0Read","capabilities":[],"tools":[],"input_artifacts":[],"output_artifacts":[],"success_criteria":"s","extra":1}"#;
        assert!(serde_json::from_str::<AgentSpec>(json).is_err());
    }
}
