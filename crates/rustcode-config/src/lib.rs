//! Rustcode disk/TOML config system.
//!
//! Leaf crate -- depends only on serde/toml/anyhow + a few small vendored helpers, so
//! every stack layer can read `config.toml` without depending on a runtime/driver
//! crate. It deliberately owns no HTTP client, no reqwest and no reporting pipeline.
//! See `docs/superpowers/plans/2026-07-11-extract-rustcode-config.md`.

/// UI language selection (`Config.language`).
pub mod locale;

/// Localization message tables + `t()`/`Msg`.
pub mod i18n;

/// Vendored leaf helpers (home-dir resolution, vision heuristic) config needs.
pub mod util;

/// `[network.proxy]` config types + process-env proxy policy. HTTP-owning crates
/// apply this policy to their own reqwest builders.
pub mod proxy;

/// Every server address the client talks to, each overridable by env with
/// today's value as the default.
pub mod endpoints;

/// Every name this build occupies locally -- config dir, ports, executables,
/// self-update scratch files -- plus the `User-Agent` it presents outbound.
/// The local-resources companion to `endpoints`.
pub mod distribution;

/// TLS-version policy for the explicit process-wide env ceiling and the
/// endpoint-scoped first-party fallback latch. Pure URL/env/atomic logic; HTTP
/// clients remain in their owning leaf/provider crates.
pub mod tls;

/// The `LspServerConfig` config type (`Config.lsp.servers`). The LSP runtime is
/// owned by `rustcode-capabilities::codeintel::lsp`.
pub mod lsp_registry;

/// The disk/TOML config system: [`Config`](config::Config) + all sub-configs,
/// load/save and paths.
pub mod config;

/// Transactional, cross-process-safe access to `config.toml`.
pub mod store;

/// A document the host keeps for the libraries — read, and edited in one step —
/// for the ones that hold secrets and may be kept encrypted, elsewhere, or both.
pub mod document;

/// Safe, UI-neutral catalog of editable non-provider settings.
pub mod settings;

/// Pure parsers for OS system-proxy descriptions: Windows ProxyServer/ProxyOverride
/// and macOS `scutil --proxy` output -> normalized HTTP(S)_PROXY / NO_PROXY values.
pub mod system_proxy;

/// Local scheduled-task model, file store, and next-run calculator.
pub mod schedule;

/// IM channel identity mapping: which `(platform, chat_id)` drives which
/// project + session. File-backed, one binding per chat, hash-named so an
/// untrusted chat id can never escape the store directory.
pub mod im_store;

/// Pure helpers for session/client tagging and git repo-origin detection.
/// No network I/O; re-homes the survivors of the removed `telemetry_legacy`
/// module.
pub mod session_mode;

pub use config::{provider::ProviderConfig, Config};
pub use distribution::RUSTCODE_USER_AGENT;
pub use document::{DocumentResult, DocumentStore};
pub use store::{ConfigCommit, ConfigRevision, ConfigSnapshot, ConfigStore};
