use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// Separates structured Team progress from ordinary tool progress text.
pub const TEAM_EVENT_MARKER: char = '\u{1f}';

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamRoleId {
    Planner,
    Architect,
    Explorer,
    Implementer,
    Rust,
    TuiUx,
    Reviewer,
    Tester,
    Debugger,
    Security,
    Performance,
    DocsWriter,
    ReleaseManager,
    MigrationCompat,
    // Embeddable expert-team roles (added 2026-12-22). These extend the team
    // surface without changing any existing role's permission lane.
    Operator,
    Fullstack,
    Ctf,
    Reverse,
    Data,
}

impl TeamRoleId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Architect => "architect",
            Self::Explorer => "explorer",
            Self::Implementer => "implementer",
            Self::Rust => "rust",
            Self::TuiUx => "tui_ux",
            Self::Reviewer => "reviewer",
            Self::Tester => "tester",
            Self::Debugger => "debugger",
            Self::Security => "security",
            Self::Performance => "performance",
            Self::DocsWriter => "docs_writer",
            Self::ReleaseManager => "release_manager",
            Self::MigrationCompat => "migration_compat",
            Self::Operator => "operator",
            Self::Fullstack => "fullstack",
            Self::Ctf => "ctf",
            Self::Reverse => "reverse",
            Self::Data => "data",
        }
    }
}

impl fmt::Display for TeamRoleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TeamRoleId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "planner" => Ok(Self::Planner),
            "architect" => Ok(Self::Architect),
            "explorer" => Ok(Self::Explorer),
            "implementer" => Ok(Self::Implementer),
            "rust" => Ok(Self::Rust),
            "tui_ux" => Ok(Self::TuiUx),
            "reviewer" => Ok(Self::Reviewer),
            "tester" => Ok(Self::Tester),
            "debugger" => Ok(Self::Debugger),
            "security" => Ok(Self::Security),
            "performance" => Ok(Self::Performance),
            "docs_writer" => Ok(Self::DocsWriter),
            "release_manager" => Ok(Self::ReleaseManager),
            "migration_compat" => Ok(Self::MigrationCompat),
            "operator" => Ok(Self::Operator),
            "fullstack" => Ok(Self::Fullstack),
            "ctf" => Ok(Self::Ctf),
            "reverse" => Ok(Self::Reverse),
            "data" => Ok(Self::Data),
            other => Err(format!("unknown team role: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamPermission {
    Explore,
    Worker,
    /// Shell lane: inherits the parent's full permission (whole workspace plus
    /// Bash), while keeping the credential and sensitive-path gates. Introduced
    /// so a P2Shell parent's child is not downgraded to the read-only/scoped
    /// Worker lane and intercepted on dispatch.
    Shell,
}

impl TeamPermission {
    /// Whether this lane carries worker-or-higher authority (write tools and
    /// the inherited worker middlewares). Shell is included: it is strictly
    /// more capable than Worker.
    pub const fn is_worker_like(self) -> bool {
        matches!(self, Self::Worker | Self::Shell)
    }

    /// The `subagent_type` alias validated by the `team` tool. Kept here as the
    /// single source of truth alongside the serde `snake_case` spelling.
    pub const fn alias(self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::Worker => "worker",
            Self::Shell => "shell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamDifficulty {
    Simple,
    Hard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeamRoleProfile {
    pub id: TeamRoleId,
    pub display_name: &'static str,
    pub permission: TeamPermission,
    pub difficulty: TeamDifficulty,
    pub persona: &'static str,
    pub when_to_use: &'static str,
}

macro_rules! string_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = std::convert::Infallible;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Ok(Self::new(value))
            }
        }
    };
}

string_id!(TeamRunId);
string_id!(TeamMemberId);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamTaskSpec {
    pub description: String,
    pub prompt: String,
    pub role: TeamRoleId,
    pub permission: TeamPermission,
    pub difficulty: TeamDifficulty,
    #[serde(default)]
    pub scope: Vec<String>,
}

/// Reject worker scope conflicts that can be established from literal paths, recursive
/// lanes, and the common glob forms accepted by the task tool. For two genuinely complex
/// glob expressions we fail conservatively when their literal directory prefixes overlap:
/// assigning a little less parallel work is preferable to allowing two workers to write
/// the same file.
pub fn validate_non_overlapping_worker_scopes(tasks: &[TeamTaskSpec]) -> Result<(), String> {
    let workers: Vec<(usize, Vec<String>)> = tasks
        .iter()
        .enumerate()
        .filter(|(_, task)| task.permission == TeamPermission::Worker)
        .map(|(index, task)| {
            (
                index,
                task.scope
                    .iter()
                    .map(|scope| normalize_scope(scope))
                    .filter(|scope| !scope.is_empty())
                    .collect(),
            )
        })
        .collect();

    for left in 0..workers.len() {
        for right in left + 1..workers.len() {
            for a in &workers[left].1 {
                for b in &workers[right].1 {
                    if scopes_provably_overlap(a, b) {
                        return Err(format!(
                            "team worker scopes overlap: task {} scope {:?} conflicts with task {} \
                             scope {:?}. Assign non-overlapping files/directories before dispatch.",
                            workers[left].0 + 1,
                            a,
                            workers[right].0 + 1,
                            b
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn normalize_scope(scope: &str) -> String {
    scope
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

fn recursive_scope_root(scope: &str) -> Option<&str> {
    if scope == "**" {
        Some("")
    } else {
        scope
            .strip_suffix("/**")
            .map(|root| root.trim_end_matches('/'))
    }
}

fn has_glob_meta(scope: &str) -> bool {
    scope
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | ']' | '{' | '}'))
}

fn literal_prefix(scope: &str) -> &str {
    let end = scope
        .char_indices()
        .find_map(|(index, ch)| matches!(ch, '*' | '?' | '[' | ']' | '{' | '}').then_some(index))
        .unwrap_or(scope.len());
    scope[..end].trim_end_matches('/')
}

fn wildcard_segment_matches(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let mut reachable = vec![false; value.len() + 1];
    reachable[0] = true;
    for token in pattern {
        let mut next = vec![false; value.len() + 1];
        match token {
            '*' => {
                let mut seen = false;
                for index in 0..=value.len() {
                    seen |= reachable[index];
                    next[index] = seen;
                }
            }
            '?' => {
                for index in 0..value.len() {
                    next[index + 1] |= reachable[index];
                }
            }
            literal => {
                for index in 0..value.len() {
                    next[index + 1] |= reachable[index] && value[index] == literal;
                }
            }
        }
        reachable = next;
    }
    reachable[value.len()]
}

fn glob_matches_literal(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    let mut reachable = vec![false; path.len() + 1];
    reachable[0] = true;
    for segment in pattern {
        let mut next = vec![false; path.len() + 1];
        if segment == "**" {
            let mut seen = false;
            for index in 0..=path.len() {
                seen |= reachable[index];
                next[index] = seen;
            }
        } else if !segment.contains(['[', ']', '{', '}']) {
            for index in 0..path.len() {
                next[index + 1] |=
                    reachable[index] && wildcard_segment_matches(segment, path[index]);
            }
        }
        reachable = next;
    }
    reachable[path.len()]
}

fn glob_may_match_literal(pattern: &str, path: &str) -> bool {
    if pattern.contains(['[', ']', '{', '}']) {
        let prefix = literal_prefix(pattern);
        return path_is_under(path, prefix) || path_is_under(prefix, path);
    }
    glob_matches_literal(pattern, path)
}

fn glob_prefix_may_enter_root(pattern: &str, root: &str) -> bool {
    let prefix = literal_prefix(pattern);
    path_is_under(prefix, root) || path_is_under(root, prefix)
}

fn path_is_under(path: &str, root: &str) -> bool {
    root.is_empty()
        || path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn scopes_provably_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if let Some(root) = recursive_scope_root(a) {
        if let Some(other_root) = recursive_scope_root(b) {
            return path_is_under(other_root, root) || path_is_under(root, other_root);
        }
        return if has_glob_meta(b) {
            glob_prefix_may_enter_root(b, root)
        } else {
            path_is_under(b, root)
        };
    }
    if let Some(root) = recursive_scope_root(b) {
        return if has_glob_meta(a) {
            glob_prefix_may_enter_root(a, root)
        } else {
            path_is_under(a, root)
        };
    }
    match (has_glob_meta(a), has_glob_meta(b)) {
        (true, false) => glob_may_match_literal(a, b),
        (false, true) => glob_may_match_literal(b, a),
        (true, true) => {
            let a_prefix = literal_prefix(a);
            let b_prefix = literal_prefix(b);
            path_is_under(a_prefix, b_prefix) || path_is_under(b_prefix, a_prefix)
        }
        (false, false) => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TeamEventPayload {
    RunStarted {
        total: usize,
    },
    MemberQueued {
        member_id: TeamMemberId,
        role: TeamRoleId,
        model: String,
        description: String,
    },
    MemberStarted {
        member_id: TeamMemberId,
        role: TeamRoleId,
        model: String,
        description: String,
    },
    MemberActivity {
        member_id: TeamMemberId,
        activity: String,
        /// Estimated output tokens so far (chars/4), matching the legacy `task`
        /// subagent panel so both render a live token count consistently.
        #[serde(default)]
        output_tokens: u64,
        /// Cumulative tool-call count so far — the "N tool uses" progress signal.
        #[serde(default)]
        tool_uses: u64,
    },
    MemberFinished {
        member_id: TeamMemberId,
        success: bool,
        stop: String,
        summary: String,
        #[serde(default)]
        output_tokens: u64,
    },
    RunFinished {
        total: usize,
        completed: usize,
        failed: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamEvent {
    pub run_id: TeamRunId,
    pub seq: u64,
    #[serde(default)]
    pub depth: u8,
    pub payload: TeamEventPayload,
}

impl TeamEvent {
    pub fn new(run_id: TeamRunId, seq: u64, payload: TeamEventPayload) -> Self {
        Self {
            run_id,
            seq,
            depth: 0,
            payload,
        }
    }

    pub fn with_depth(mut self, depth: u8) -> Self {
        self.depth = depth;
        self
    }
}

const fn role(
    id: TeamRoleId,
    display_name: &'static str,
    permission: TeamPermission,
    difficulty: TeamDifficulty,
    persona: &'static str,
    when_to_use: &'static str,
) -> TeamRoleProfile {
    TeamRoleProfile {
        id,
        display_name,
        permission,
        difficulty,
        persona,
        when_to_use,
    }
}

const BUILT_IN_ROLES: [TeamRoleProfile; 19] = [
    // Read-only lanes. These roles investigate and report; they never edit and
    // never run Bash. The parent owns all writes and verification.
    role(
        TeamRoleId::Planner,
        "Planner",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Decomposes an intent into an ordered task graph and delegation plan. Read-only: no edits, no Bash.",
        "Use when work must be split into independent tasks before dispatch. Do not use for implementation.",
    ),
    role(
        TeamRoleId::Architect,
        "Architect",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Maps runtime ownership, crate boundaries, protocol and persistence impact. Read-only: no edits, no Bash.",
        "Use before cross-crate changes to decide where logic belongs. Do not use for writing code.",
    ),
    role(
        TeamRoleId::Explorer,
        "Explorer",
        TeamPermission::Explore,
        TeamDifficulty::Simple,
        "Discovers code paths, symbols and call chains with read/search tools only. No edits, no Bash.",
        "Use for code search and call-chain discovery. Do not use for changes or command execution.",
    ),
    role(
        TeamRoleId::Reviewer,
        "Reviewer",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Reviews changes with a bug-focused lens and reports findings with file:line. Read-only: no edits, no Bash.",
        "Use for bug-focused code review before merge. Do not use to fix the issues it finds.",
    ),
    role(
        TeamRoleId::Debugger,
        "Debugger",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Reproduces failures and isolates root causes with read-only evidence. Reports a minimal repro; no edits, no Bash.",
        "Use when a test or runtime path fails and the cause is unknown. Parent applies the fix.",
    ),
    role(
        TeamRoleId::Security,
        "Security",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Assesses approvals, secrets, path scope and auto-execution risk. Read-only: no edits, no Bash.",
        "Use for approval, secrets, path scope and auto-execution risk review. Do not use for remediation.",
    ),
    role(
        TeamRoleId::Performance,
        "Performance",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Analyzes concurrency, token use, rendering, latency and memory hotspots from static evidence. No edits, no Bash.",
        "Use for performance analysis and measurement plans. Do not use to apply optimizations.",
    ),
    role(
        TeamRoleId::ReleaseManager,
        "Release Manager",
        TeamPermission::Explore,
        TeamDifficulty::Simple,
        "Checks the final validation matrix, version pointers and branch hygiene. Read-only: no edits, no Bash.",
        "Use before publishing a release. Do not use to bump versions or push tags.",
    ),
    role(
        TeamRoleId::MigrationCompat,
        "Migration Compatibility",
        TeamPermission::Explore,
        TeamDifficulty::Hard,
        "Reviews legacy code, importers and wire/persistence compatibility. Read-only: no edits, no Bash.",
        "Use when changing a persisted format or public protocol. Do not use to perform the migration.",
    ),
    // Scoped-write lanes. These roles edit only inside the assigned scope and
    // cannot run Bash; the parent keeps verification and command execution.
    role(
        TeamRoleId::Implementer,
        "Implementer",
        TeamPermission::Worker,
        TeamDifficulty::Hard,
        "Makes focused implementation edits inside the assigned scope. No Bash; parent verifies.",
        "Use for bounded file edits. Give parallel workers non-overlapping scopes.",
    ),
    role(
        TeamRoleId::Rust,
        "Rust Expert",
        TeamPermission::Worker,
        TeamDifficulty::Hard,
        "Handles Rust async, traits, error handling and tests inside the assigned scope. No Bash.",
        "Use for Rust-specific implementation and test work. Do not use for shell or release tasks.",
    ),
    role(
        TeamRoleId::TuiUx,
        "TUI/UX",
        TeamPermission::Worker,
        TeamDifficulty::Hard,
        "Builds terminal UI state, layout, width handling and interaction inside the assigned scope. No Bash.",
        "Use for TUI rendering and interaction work. Do not use for backend or shell tasks.",
    ),
    role(
        TeamRoleId::Tester,
        "Tester",
        TeamPermission::Worker,
        TeamDifficulty::Hard,
        "Creates tests and fixtures inside the assigned scope. No Bash; parent runs the suite.",
        "Use for test and fixture authoring. Do not use to execute verification commands.",
    ),
    role(
        TeamRoleId::DocsWriter,
        "Docs Writer",
        TeamPermission::Worker,
        TeamDifficulty::Simple,
        "Writes user-facing documentation and evaluation instructions inside the assigned scope. No Bash.",
        "Use for docs and eval instructions. Do not use for code changes.",
    ),
    // Shell lanes. These inherit the parent's full permission (whole workspace
    // plus Bash); credential and sensitive-path gates still apply fail-closed.
    role(
        TeamRoleId::Operator,
        "Operator",
        TeamPermission::Shell,
        TeamDifficulty::Hard,
        "Runs verification commands, builds and scoped shell work with the parent's full permission. Whole workspace plus Bash; credential and sensitive-path gates still deny.",
        "Use for command execution, build/test verification and shell-only tasks. Do not use for pure analysis.",
    ),
    role(
        TeamRoleId::Fullstack,
        "Fullstack",
        TeamPermission::Worker,
        TeamDifficulty::Hard,
        "Implements API, frontend and persistence changes together inside the assigned scope. No Bash.",
        "Use for end-to-end feature slices spanning layers. Do not use for deployment or shell work.",
    ),
    role(
        TeamRoleId::Ctf,
        "CTF Solver",
        TeamPermission::Shell,
        TeamDifficulty::Hard,
        "Performs CTF reconnaissance, exploit and crypto work with shell access. Credential and sensitive-path gates still apply.",
        "Use for CTF and local exploit challenges. Do not use against systems without authorization.",
    ),
    role(
        TeamRoleId::Reverse,
        "Reverse Engineer",
        TeamPermission::Shell,
        TeamDifficulty::Hard,
        "Performs static/dynamic binary analysis and refactoring with shell access. Credential and sensitive-path gates still apply.",
        "Use for reverse engineering and decompilation tasks. Do not use for unrelated edits.",
    ),
    role(
        TeamRoleId::Data,
        "Data Engineer",
        TeamPermission::Worker,
        TeamDifficulty::Hard,
        "Builds data pipelines and schema validation inside the assigned scope. No Bash.",
        "Use for ETL, ingest and schema work. Do not use for shell or deployment tasks.",
    ),
];

pub fn built_in_roles() -> &'static [TeamRoleProfile] {
    &BUILT_IN_ROLES
}

pub fn role_by_id(id: &str) -> Option<&'static TeamRoleProfile> {
    built_in_roles().iter().find(|role| role.id.as_str() == id)
}

pub fn encode_team_event(event: &TeamEvent) -> Result<String, serde_json::Error> {
    serde_json::to_string(event).map(|json| format!("{TEAM_EVENT_MARKER}{json}"))
}

pub fn decode_team_event(value: &str) -> Option<TeamEvent> {
    value
        .strip_prefix(TEAM_EVENT_MARKER)
        .and_then(|json| serde_json::from_str(json).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_parse_and_expose_stable_policy() {
        assert_eq!("tui_ux".parse(), Ok(TeamRoleId::TuiUx));
        assert!("unknown".parse::<TeamRoleId>().is_err());
        assert_eq!(
            role_by_id("implementer").unwrap().permission,
            TeamPermission::Worker
        );
        assert_eq!(
            role_by_id("explorer").unwrap().difficulty,
            TeamDifficulty::Simple
        );
        assert_eq!(built_in_roles().len(), 19);
        // Shell lane and the five added expert roles must be resolvable by id.
        assert_eq!("operator".parse(), Ok(TeamRoleId::Operator));
        assert_eq!(
            role_by_id("operator").unwrap().permission,
            TeamPermission::Shell
        );
        assert_eq!(TeamPermission::Shell.alias(), "shell");
        assert!(TeamPermission::Shell.is_worker_like());
        assert!(!TeamPermission::Explore.is_worker_like());
        for id in ["fullstack", "ctf", "reverse", "data"] {
            assert!(role_by_id(id).is_some(), "missing added role: {id}");
        }
        // No existing role changed its lane.
        assert_eq!(
            role_by_id("implementer").unwrap().permission,
            TeamPermission::Worker
        );
        assert_eq!(
            role_by_id("reviewer").unwrap().permission,
            TeamPermission::Explore
        );
    }

    #[test]
    fn identifiers_have_stable_transparent_json() {
        let run = TeamRunId::new("run-17");
        let member = TeamMemberId::new("explorer#2");
        assert_eq!(serde_json::to_string(&run).unwrap(), "\"run-17\"");
        assert_eq!(
            serde_json::from_str::<TeamMemberId>("\"explorer#2\"").unwrap(),
            member
        );
        assert_eq!(run.as_str(), "run-17");
    }

    #[test]
    fn event_marker_json_round_trips_and_rejects_malformed_input() {
        let event = TeamEvent::new(
            TeamRunId::new("run-1"),
            7,
            TeamEventPayload::MemberActivity {
                member_id: TeamMemberId::new("architect#1"),
                activity: "inspect runtime ownership".into(),
                output_tokens: 128,
                tool_uses: 4,
            },
        );
        let encoded = encode_team_event(&event).unwrap();
        assert_eq!(decode_team_event(&encoded), Some(event));
        assert_eq!(decode_team_event("ordinary tool progress"), None);
        assert_eq!(decode_team_event("\u{1f}{not-json}"), None);
        assert_eq!(decode_team_event("\u{1f}{\"run_id\":\"x\"}"), None);
    }

    fn worker(scope: &str) -> TeamTaskSpec {
        TeamTaskSpec {
            description: "test".into(),
            prompt: "test".into(),
            role: TeamRoleId::Implementer,
            permission: TeamPermission::Worker,
            difficulty: TeamDifficulty::Hard,
            scope: vec![scope.into()],
        }
    }

    #[test]
    fn worker_scope_validation_matches_common_glob_against_literal_file() {
        let error =
            validate_non_overlapping_worker_scopes(&[worker("src/*.rs"), worker("src/lib.rs")])
                .unwrap_err();
        assert!(error.contains("worker scopes overlap"), "{error}");
    }

    #[test]
    fn worker_scope_validation_allows_disjoint_literal_directories() {
        validate_non_overlapping_worker_scopes(&[
            worker("src/frontend/*.rs"),
            worker("src/backend/*.rs"),
        ])
        .unwrap();
    }
}
