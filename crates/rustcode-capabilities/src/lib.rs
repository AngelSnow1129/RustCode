//! rustcode-capabilities -- **L1 capabilities** layered on the neutral
//! `rustcode-kernel` (L0).
//!
//! # Layering rule (compile-enforced)
//!
//! This crate depends ONLY on `rustcode-kernel` (L0) + third-party crates. It must
//! NEVER depend on `rustcode-core` or any L2/L3 crate. That one-directional edge is
//! what keeps the kernel neutral: every *concrete* capability (a real provider, a
//! real tool, an MCP client, a skill loader) lives up here, never down in the
//! kernel. `cargo tree -p rustcode-capabilities` must not contain `rustcode-core`.
//!
//! # Capabilities are cargo-feature-gated
//!
//! A downstream embedder pulls in only what it needs, so e.g. a build that only
//! wants providers never compiles the (future) MCP/skills transitive deps:
//!   - `provider` (default): real [`LlmProvider`](rustcode_kernel::provider::LlmProvider)
//!     adapters -- OpenAI-compatible (GLM / DeepSeek / ...), Anthropic Messages (Claude),
//!     and Ollama native (`/api/chat`).
//!   - (future) `tools`, `mcp`, `skills`, `codeintel`.

// Redirect `RUSTCODE_HOME` to a throwaway temp dir before libtest spawns any thread,
// so the crate's own unit tests never persist sessions/config/memory into the
// developer's real `~/.rustcode`. Feature-independent (std + dev-deps only); kept at
// crate root so it is NOT inside a feature-gated module. Each `tests/*.rs` integration
// binary carries its own copy (separate binaries don't share this ctor).
#[cfg(test)]
#[ctor::ctor]
fn _isolate_rustcode_home() {
    rustcode_kernel::test_support::isolate_home();
}

/// Reusable, provider-agnostic [`rustcode_kernel::hook::LifecycleHooks`]
/// implementations (e.g. [`hooks::WireLogHooks`]). Depends only on the kernel, so it
/// is always available regardless of which capability features are enabled.
pub mod hooks;

/// Best-effort native-runtime datalog writer. It observes the final kernel request and
/// records the historical per-turn Markdown + per-round JSONL layout.
#[cfg(feature = "session")]
pub mod datalog;

/// The `<system-reminder>` convention -- one constructor ([`reminder::system_reminder`]) so
/// every runtime-context injector wraps consistently and the wrapper can't be forgotten.
/// Dependency-free, so it is always available regardless of capability features.
pub mod reminder;

/// Provider- and UI-neutral contracts shared by Team Agent orchestration and drivers.
pub mod team;

/// Pure data types and functions for expert-team orchestration. No I/O, no runtime
/// lifecycle; mounting into the CLI is a separate wiring step.
pub mod agency;

/// One predicate for "would a DIFFERENT model plausibly survive this failure?",
/// shared by the subagent driver and the main-agent runtime so the two cannot
/// drift (FR-6.1 of `docs/model-fallback-requirements.md`). Depends only on the
/// kernel, so it is always available regardless of capability features.
pub mod fallback;

/// Claude-Code-compatible EXTERNAL hooks ([`cc_hooks::CCExternalHooks`]) -- runs the
/// user's `hooks.json` commands on the kernel's [`LifecycleHooks`]/[`ToolMiddleware`]
/// seams (the port of core's hook engine onto the native stack). Opt-in: spawns
/// subprocesses, so it pulls `tokio/process` + `dirs`.
#[cfg(feature = "cc-hooks")]
pub mod cc_hooks;

/// Cache-friendly history compaction strategy ([`compaction::StubCompaction`]) -- a
/// [`rustcode_kernel::message::CompactionStrategy`] that stubs old tool results in place.
/// Kernel-only deps, so it is always available regardless of capability features.
pub mod compaction;

/// Shared `$RUSTCODE_HOME` path resolution for the persisting capabilities -- one
/// home for the rule (and for documenting its single known `sudo` divergence from
/// production). Internal; compiled only when a feature that persists needs it.
/// `provider` also needs it for wire dumps; `tools` needs it for the credential-path gate.
#[cfg(any(
    feature = "mcp",
    feature = "session",
    feature = "memory",
    feature = "provider",
    feature = "tools"
))]
pub(crate) mod paths;

/// Shared L1 process utilities (console-window suppression, `shell_command`,
/// UTF-8 locale, `is_running_as_admin`) -- used here and by the CLI/TUI drivers, so
/// `capabilities` owns them without depending on `core`. `shell_command` +
/// `is_running_as_admin` mirror core's copies until core is retired (see module doc).
pub mod process_utils;

/// ONE home for Windows path normalization (native-canonical internally,
/// forward-slash at the LLM/UI boundary). `pub` so native drivers and L2 crates
/// (`review`, `clix`, `coding`) can reuse it. Local copy of
/// `core::tool::strip_verbatim_prefix` (L1 must not depend on `core`).
pub mod pathnorm;

/// Unified outbound HTTP: the ONE client factory (TLS trust roots / proxy /
/// timeouts / UA / redirects), the non-LLM external-service config, and the
/// `brief`+`detail` error pair. Pulled in by every feature that performs egress
/// (`provider`, `web`, `mcp`) -- never enabled directly, so a lean build
/// with none of them compiles no HTTP stack at all. See [`egress`].
#[cfg(feature = "egress")]
pub mod egress;

/// IM channel connectivity probe (DingTalk gateway handshake) -- one
/// implementation shared by the CLI adapter and the daemon's
/// `/im/channels/test` route. HTTP-only: the WebSocket long connection stays in
/// the CLI driver. Pulled in by the opt-in `im` feature (which implies
/// `egress`).
#[cfg(feature = "im")]
pub mod im_probe;

/// Proxy policy for outbound HTTP clients -- a self-contained mirror of
/// `core::proxy` (reads the process `RUSTCODE_PROXY_MODE` env) so native clients
/// honor `no_proxy` without `capabilities` depending on `core`. Compiled
/// whenever a reqwest-using capability is enabled.
#[cfg(any(feature = "provider", feature = "web", feature = "mcp"))]
pub(crate) mod proxy;

/// Ungated path helpers (leading-`~` expansion, home dir) shared by the `tools` and
/// `codeintel` families so model-supplied paths resolve identically across both -- see
/// [`pathutil`]. Free of any feature `cfg` because `codeintel` is independent of `tools`.
pub(crate) mod pathutil;

/// File-surface boundary predicates for the daemon `/fs/*` endpoints: the ONE
/// predicate for "may this request touch this path?" (root confinement +
/// sensitive paths + no-auth fail-closed + size/binary caps). Gated on `tools`
/// because it reuses the tools-side `looks_binary` / `path_is_sensitive`.
/// See `docs/plans/2026-09-25-file-surface-security.md`.
#[cfg(feature = "tools")]
pub mod fs_boundary;

/// Cross-platform atomic file write (tempfile -> fsync -> persist -> parent-dir fsync).
/// Ported from `rustcode-core`'s `fs_atomic` for the `plugin` feature (trust store).
/// Opt-in behind `feature = "plugin"` or `feature = "mcp"` (the mcp trust store
/// uses `atomic_write` for the security-sensitive `mcp_trust.json`).
#[cfg(any(feature = "plugin", feature = "mcp"))]
pub mod fs;

/// Plugin subsystem: loader / installer / marketplace / manifest / trust store.
/// Faithful port of `core::plugin` as a v2 migration target for the front-ends.
/// Synchronous (shells out to `git` via `std::process` -- no async runtime).
/// Opt-in behind `feature = "plugin"`.
#[cfg(feature = "plugin")]
pub mod plugin;

#[cfg(feature = "provider")]
pub mod provider;

/// Askpass: a Unix-domain-socket server + wrapper script that redirect the password
/// prompts of `sudo`/`ssh` children (spawned by the [`tools`] `bash` capability) to the
/// host UI instead of the tty. Unix-only -- `sudo`/`ssh`'s `*_ASKPASS` mechanism does not
/// exist on Windows. The host (TUI/daemon) drives [`askpass::server::start`] +
/// [`askpass::set_env`]; the `bash` tool reads [`askpass::current_env`] to inject the env.
#[cfg(unix)]
pub mod askpass;

/// Desktop / terminal notifications: fires an OS-native or terminal-protocol notification
/// (kitty OSC 99, OSC 777, iTerm2 OSC 9, `notify-send`, `terminal-notifier`/`osascript`)
/// when a turn finishes or an approval is pending. A host (TUI/cli) feeds terminal-focus
/// state via [`notify::set_terminal_focus_state`] and maps its turn-stop reason
/// into [`notify::NotifyStopReason`] before calling [`notify::notify`]. Reads
/// `NotificationConfig` from the config leaf; carries no dependency on any engine crate.
#[cfg(feature = "notify")]
pub mod notify;

/// One-time project setup/install: scan -> seed config -> atomic writes (file-locked).
/// Reads i18n + Config from the config leaf. Opt-in (NOT default).
#[cfg(feature = "setup")]
pub mod setup;

/// Real, NEUTRAL coding [`Tool`](rustcode_kernel::tool::Tool)s -- fs `read`/`write`/
/// `edit`/`list` + `bash` + `grep`/`glob` -- plus a generic
/// [`ApprovalMiddleware`](tools::ApprovalMiddleware). Each runs against the kernel's
/// minimal `ToolContext` with NO coding enrichments; see [`tools`] for the trust model.
#[cfg(feature = "tools")]
pub mod tools;

/// `@`-mention infrastructure: token detection + a gitignore-aware project file
/// index with cross-level substring matching. Shared by the TUI popup and the
/// daemon `/fs/search` endpoint so the webui picker matches CLI behavior.
#[cfg(feature = "tools")]
pub mod file_index;

/// External-agent subagent drivers: drive Claude Code / Codex as named subagent
/// tools. Backend-neutral contract + CLI adapters. See
/// `docs/plans/2026-08-21-external-agent-subagent-drivers-spec.md`.
#[cfg(feature = "tools")]
pub mod subagent;

/// Code-intelligence capability: tree-sitter `list_symbols` / `read_symbol` over 12
/// languages. Single-file + stateless (no shared index, no ctx coupling). Opt-in
/// `codeintel` feature (heavy grammar compilation). See [`codeintel`].
#[cfg(feature = "codeintel")]
pub mod codeintel;

/// Skills capability: a markdown/frontmatter skill loader + `use_skill` / `list_skills`
/// tools (Claude-Code-compatible). Opt-in `skills` feature. See [`skills`].
#[cfg(feature = "skills")]
pub mod skills;

/// MCP (Model Context Protocol) capability: connect external MCP servers over
/// stdio / HTTP(SSE) (with OAuth), discover their tools, and surface them as kernel
/// [`Tool`](rustcode_kernel::tool::Tool)s (`mcp__{server}__{tool}`). Ported from
/// `rustcode-core::mcp` with zero core dependency. Opt-in `mcp` feature. See [`mcp`].
#[cfg(feature = "mcp")]
pub mod mcp;

/// Session persistence + cross-session recall: a two-tier on-disk store (a per-turn
/// compacted `<id>.snapshot` for RESUME + an append-only, never-compacted `<id>.jsonl`
/// transcript for RECALL), driven entirely by kernel seams ([`SnapshotHook`](session::SnapshotHook)
/// / [`TranscriptHook`](session::TranscriptHook) on the `turn_complete` terminal hook, a
/// `recall` tool, a current-date injection hook). Wall-clock lives only here (the kernel
/// is clock-free). Opt-in `session` feature. See [`session`].
#[cfg(feature = "session")]
pub mod session;

/// User-driven persistent memory: the production `memory.md` store (global
/// `$RUSTCODE_HOME/memory.md` + per-project `<root>/.rustcode/memory.md` -- the SAME
/// files production reads/writes, so the two stacks share one memory) + a
/// [`MemoryHook`](memory::MemoryHook) that injects the merged entries as a system
/// message at `session_start` (fresh sessions only -- a resumed snapshot already
/// carries it). v1 has NO model-facing remember/forget tools: the store is written by
/// the user via driver slash-commands. Opt-in `memory` feature. See [`memory`].
#[cfg(feature = "memory")]
pub mod memory;
