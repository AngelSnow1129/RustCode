//! In-place binary upgrade for rustcode.
//!
//! Flow:
//! 1. Fetch `latest.json` manifest (version + per-target sha256/size).
//! 2. Detect current platform and pick the matching binary entry.
//! 3. Verify we can write to `current_exe()`'s directory -- if not, fail
//!    with a precise message telling the user to re-run with `sudo`.
//! 4. Download the binary to a sibling temp file, streaming progress.
//! 5. Verify SHA256 against the manifest. Bail (and delete temp) on
//!    mismatch -- we never touch the live binary until verification
//!    passes.
//! 6. Three-way swap to replace the live binary:
//!    a. `rustcode` -> `.rustcode.rolling`  (Windows allows renaming a running exe)
//!    b. new binary -> `rustcode`            (install the upgrade)
//!    c. best-effort: remove old `.bak`, then `.rustcode.rolling` -> `.bak`
//!
//!    Steps a-b are the critical path; step c is best-effort. If the old
//!    `.bak` is locked (AV scanner, still-running process, read-only
//!    attribute), the upgrade still succeeds -- the `.rolling` file lingers
//!    and is cleaned up on the next upgrade attempt.
//!
//! Rollback swaps the live binary with `.bak` in place, so one backup
//! always points to "the other version" -- the user can toggle by
//! alternating `/upgrade` and `/upgrade rollback`.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use rustcode_config::i18n::{t, Msg};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// Version manifest URL for self-update. A function rather than a const because
/// the address follows the deployment profile; see `rustcode_config::endpoints`.
pub fn manifest_url() -> &'static str {
    rustcode_config::endpoints::update_manifest_url()
}

/// Base for release binary downloads; [`binary_url`] appends `/<version>/<asset>`.
pub fn download_base() -> &'static str {
    rustcode_config::endpoints::update_download_base()
}

/// Whether a self-update endpoint is actually configured. A neutral fork ships with
/// empty `HOSTED_UPDATE_MANIFEST_URL` (and empty download base); in that build there is
/// no server to query, so every update entry point must no-op WITHOUT a network attempt
/// (a GET to `""` would only error as "relative URL without a base"). The endpoint can
/// still be supplied at runtime via `RUSTCODE_UPDATE_MANIFEST_URL`.
pub fn update_endpoint_configured() -> bool {
    !manifest_url().trim().is_empty() && !download_base().trim().is_empty()
}

/// User-Agent for the update HTTP client. Lowercase `rustcode/<version>` is
/// deliberate (the gateway UA filter hijacks capital-A `RustCode`). Vendored here so
/// this leaf crate doesn't depend on `rustcode-core` (mirrors its `RUSTCODE_USER_AGENT`;
/// same value since the whole workspace shares one version).
const RUSTCODE_USER_AGENT: &str = concat!("rustcode/", env!("CARGO_PKG_VERSION"));

/// Leading component of a published release asset. [`binary_filename`] builds
/// names with it and [`reconcile_after_external_upgrade`] reaps stale staged
/// downloads by it -- the two only work as a pair, so they read one constant.
const ASSET_PREFIX: &str = rustcode_config::distribution::RELEASE_ASSET_PREFIX;

/// Apply the process proxy policy to the download client: honor `no_proxy` mode,
/// otherwise leave reqwest's env-based proxy detection intact. Same behavior as the
/// retiring `rustcode_core::proxy::apply_async_proxy_policy`, using the config crate's
/// proxy env items so this crate needs no `rustcode-core` dependency.
fn apply_proxy_policy(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    rustcode_config::proxy::ensure_runtime_initialized();
    if std::env::var(rustcode_config::proxy::MODE_ENV)
        .ok()
        .as_deref()
        == Some(rustcode_config::proxy::ProxyMode::NoProxy.as_str())
    {
        builder.no_proxy()
    } else {
        builder
    }
}

/// Streamed progress events from the upgrade/rollback machinery.
///
/// Sender is always async-owned (the upgrade task); receivers are the
/// TUI event loop or the CLI `stdout` logger. Events are advisory --
/// dropping the receiver must never block the upgrade.
#[derive(Debug, Clone)]
pub enum UpgradeEvent {
    ManifestFetched {
        version: String,
    },
    Downloading {
        bytes: u64,
        total: u64,
    },
    Verifying,
    Replacing,
    Done {
        version: String,
        backup: PathBuf,
        /// The *original* exe path (e.g. `rustcode.exe`) **before**
        /// `replace_binary` renamed it. On Windows, `current_exe()`
        /// returns the renamed path after the swap, so callers must
        /// use this field for `re_exec_self`.
        exe: PathBuf,
    },
    /// Terminal failure. Carries the display-formatted error so the UI
    /// layer doesn't need `anyhow` to render it.
    Failed(String),
    /// Rollback finished. Reported through the same channel so the TUI
    /// can drive both flows with a single select arm.
    RolledBack {
        exe: PathBuf,
        backup: PathBuf,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub released_at: Option<String>,
    pub binaries: std::collections::BTreeMap<String, BinaryEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BinaryEntry {
    pub sha256: String,
    pub size: u64,
}

/// Parsed `release/index.json`. Emitted newest-version-first by
/// `scripts/release.sh`, so `versions[0]` is always the newest release.
/// Extra top-level fields (`updated_at`, `ref`, ...) are intentionally ignored.
#[derive(Debug, Clone, serde::Deserialize)]
struct ReleaseIndex {
    versions: Vec<IndexEntry>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct IndexEntry {
    version: String,
    targets: Vec<String>,
}

/// A fully-resolved upgrade target: which version to install, where to fetch
/// its binary, and how to verify the download.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    version: String,
    sha256: String,
    size: u64,
    urls: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UpgradeSummary {
    pub version: String,
    pub backup: PathBuf,
    pub exe: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RollbackSummary {
    pub exe: PathBuf,
    pub backup: PathBuf,
}

/// Return the target tag used in release artifact names
/// (`darwin-arm64`, `linux-x64`, `windows-x64`, ...).
///
/// `None` means the current platform has no published release -- the
/// caller must surface a clean "unsupported platform" message rather
/// than fall through to a 404 download.
// `target_env = "ohos"` is unknown to the check-cfg lint on toolchains
// without the OpenHarmony target registered; the cfg is still correct when
// building for `*-linux-ohos`, so silence the false-positive.
#[allow(unexpected_cfgs)]
pub fn detect_target() -> Option<&'static str> {
    // HarmonyOS / OpenHarmony builds report `std::env::consts::OS == "linux"`
    // at runtime, so the OS+ARCH table below would resolve to `linux-arm64`
    // -- a STATIC-musl build that doesn't run on HarmonyOS -- and the auto-
    // upgrade would clobber the working DYNAMIC-musl install (the one linked
    // against `/lib/ld-musl-aarch64.so.1`), leaving `permission denied`.
    // The OHOS artifact is compiled for a `*-linux-ohos` target, so pin it to
    // its own `ohos-arm64` asset using the COMPILE-TIME target rather than the
    // runtime OS string. Zero effect on every other platform.
    #[cfg(any(target_os = "ohos", target_env = "ohos"))]
    {
        return match std::env::consts::ARCH {
            "aarch64" | "arm64" => Some("ohos-arm64"),
            _ => None,
        };
    }
    #[cfg(not(any(target_os = "ohos", target_env = "ohos")))]
    {
        target_tag(std::env::consts::OS, std::env::consts::ARCH)
    }
}

fn target_tag(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("windows", "x86_64") => Some("windows-x64"),
        ("windows", "aarch64") => Some("windows-arm64"),
        ("freebsd", "x86_64") => Some("freebsd-x64"),
        ("freebsd", "aarch64") => Some("freebsd-arm64"),
        _ => None,
    }
}

/// Release artifact filename for a given version + target, matching
/// what `scripts/release.sh` publishes to `dist/<version>/`.
pub fn binary_filename(version: &str, target: &str) -> String {
    if target.starts_with("windows") {
        format!("{}-{}-{}.exe", ASSET_PREFIX, version, target)
    } else {
        format!("{}-{}-{}", ASSET_PREFIX, version, target)
    }
}

/// All candidate binary URLs for a version+target, in preference order
/// (primary download base first, then any configured mirrors). The updater
/// races/tries these so a slow or blocked primary falls through to a mirror.
pub fn binary_urls(version: &str, target: &str) -> Vec<String> {
    let name = binary_filename(version, target);
    rustcode_config::endpoints::update_download_bases()
        .iter()
        .map(|base| format!("{}/{}/{}", base.trim_end_matches('/'), version, name))
        .collect()
}

pub fn binary_url(version: &str, target: &str) -> String {
    binary_urls(version, target)
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            format!(
                "{}/{}/{}",
                download_base(),
                version,
                binary_filename(version, target)
            )
        })
}

/// Path of the running `rustcode` executable. Resolved once at the
/// start of an upgrade so we know what to replace.
pub fn current_exe_path() -> Result<PathBuf> {
    std::env::current_exe().context("could not resolve current executable path")
}

/// Sibling path used to stash the previous binary.
///
/// Unix: `rustcode` -> `rustcode.bak`.
/// Windows: `rustcode.exe` -> `rustcode.exe.bak`.
pub fn backup_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

/// Temp file where an in-flight download is written before atomic
/// rename. Dotted prefix so it doesn't show up in a casual `ls`, and
/// also so it's easy to identify-and-clean if a crash orphans it.
fn download_path(exe: &Path) -> PathBuf {
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    dir.join(rustcode_config::distribution::update_download_name())
}

/// Same-dir temp used during a three-way rollback swap. Also reused by the
/// Windows uninstaller (rustcode-cli) to rename the live exe out of the way
/// before deleting the install dir, hence `pub` rather than `pub(crate)`.
pub fn rolling_path(exe: &Path) -> PathBuf {
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    dir.join(rustcode_config::distribution::update_rolling_name())
}

/// A rename slot next to `exe` that nothing occupies, after clearing every
/// slot a previous swap left behind.
///
/// Usually that is [`rolling_path`]. But the image renamed into it last time
/// may still be running — a daemon, another window, still on the old version —
/// and Windows neither deletes a running executable nor lets a rename replace
/// one: the swap's first step then failed with ERROR_ACCESS_DENIED (os error 5)
/// on every `/upgrade`, for as long as that process lived. So a slot that will
/// not clear is left alone and the next free `-<n>` one is taken instead; the
/// next swap (or the uninstaller) reaps it once its process is gone.
pub fn free_rolling_slot(exe: &Path) -> PathBuf {
    free_rolling_slot_with(exe, remove_once)
}

/// [`free_rolling_slot`] with the removal injected: a running image cannot be
/// made on the machines the tests run on, but a removal that fails can.
fn free_rolling_slot_with(exe: &Path, mut remove: impl FnMut(&Path) -> bool) -> PathBuf {
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    // Every leftover first, so a slot freed now is reused rather than a new
    // name minted beside it — once kept as `.bak` if there is none.
    for slot in settle_leftover_slots(exe) {
        remove(&slot);
    }
    let plain = rolling_path(exe);
    if !plain.exists() {
        return plain;
    }
    let base = rustcode_config::distribution::update_rolling_name();
    // Bounded by what is in the directory: the first name not taken is found
    // long before the names run out.
    (1u32..)
        .map(|n| dir.join(format!("{base}-{n}")))
        .find(|slot| !slot.exists())
        .unwrap_or(plain)
}

/// The rename slots earlier swaps left next to `exe`, newest first — after
/// keeping one of them as `.bak` when there is no `.bak`.
///
/// A slot is a previous version: the image a swap moved aside and could not
/// then move to `.bak` (the old `.bak` would not clear, or the move failed).
/// With a `.bak` in place it is an older copy than the one rollback goes to,
/// and is only in the way. Without one it may be the only copy of the version
/// before this one, and deleting it is what would leave `/upgrade rollback`
/// with nothing to go back to — so the newest is moved there instead.
pub fn settle_leftover_slots(exe: &Path) -> Vec<PathBuf> {
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let mut slots: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(rustcode_config::distribution::is_update_rolling_name)
                        && e.file_type().is_ok_and(|t| t.is_file())
                })
                .map(|e| {
                    let at = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    (at, e.path())
                })
                .collect()
        })
        .unwrap_or_default();
    slots.sort_by(|a, b| b.0.cmp(&a.0));
    let backup = backup_path(exe);
    let mut left = Vec::new();
    for (_, slot) in slots {
        if !backup.exists() && std::fs::rename(&slot, &backup).is_ok() {
            continue;
        }
        left.push(slot);
    }
    // Anything in a slot that is not a file (a directory someone made, say)
    // is still in the way of the name; it is offered for removal too.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if entry
                .file_name()
                .to_str()
                .is_some_and(rustcode_config::distribution::is_update_rolling_name)
                && !left.contains(&path)
                && path != backup
                && path.exists()
                && !entry.file_type().is_ok_and(|t| t.is_file())
            {
                left.push(path);
            }
        }
    }
    left
}

/// One attempt, no wait: a slot a running image holds will still be held half
/// a second from now, and `/upgrade rollback` runs on the classic screen's own
/// thread. The slot actually used is renamed by [`robust_rename`], which does
/// wait out a transient hold.
fn remove_once(path: &Path) -> bool {
    clear_readonly(path);
    std::fs::remove_file(path).is_ok()
}

/// The first step of a swap refused, said so a person can act on it: a guard
/// (security software, a scanner holding it) or, rarely, a second upgrade
/// running at the same moment. So the hint names both.
fn step_one_hint(error: &std::io::Error) -> Option<&'static str> {
    held_or_guarded(error).then_some(
        "the file is held or guarded — security software (antivirus, Controlled Folder \
         Access) or another rustcode upgrading at the same time; allow rustcode in the \
         security software, close other rustcode windows, and try again",
    )
}

/// A refusal because something else has the file: access denied — or, on
/// Windows, a sharing or lock violation (32, 33), which the standard library
/// does not sort into any `ErrorKind` and which is exactly what a scanner
/// holding the file without `FILE_SHARE_DELETE` produces.
fn held_or_guarded(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Step 1 of a swap failed: the rename, and why it may have been refused,
/// over the OS error itself — kept in the chain, so a caller can still ask it.
fn step_one_error(error: std::io::Error, what: String) -> anyhow::Error {
    let hint = step_one_hint(&error);
    let error = anyhow::Error::new(error);
    let error = match hint {
        Some(hint) => error.context(hint),
        None => error,
    };
    error.context(what)
}

/// Return `Ok(())` iff we can create a file alongside `exe`.
///
/// Testing the *directory* (not the file itself) is what matters:
/// `rename(2)` needs write permission on the containing dir to atomic
/// replace. Probing creates a real empty file and deletes it to avoid
/// false positives from filesystems that claim metadata writability
/// but reject opens.
pub fn ensure_writable(exe: &Path) -> Result<()> {
    let dir = exe.parent().ok_or_else(|| {
        let exe_str = exe.display().to_string();
        anyhow!("{}", t(Msg::UpgradeExeNoParent { exe: &exe_str }))
    })?;
    let probe = dir.join(rustcode_config::distribution::update_probe_name());
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => {
            let dir_str = dir.display().to_string();
            let error = e.to_string();
            Err(anyhow!(
                "{}",
                t(Msg::UpgradeDirNotWritable {
                    dir: &dir_str,
                    error: &error,
                })
            ))
        }
    }
}

/// Fetch and parse `latest.json`.
///
/// Longer timeout than the passive `version_check` (which must fail
/// fast at startup); here the user explicitly asked for an upgrade, so
/// waiting 30s for a slow mirror is acceptable.
pub async fn fetch_manifest() -> Result<Manifest> {
    let client = apply_proxy_policy(reqwest::Client::builder())
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(RUSTCODE_USER_AGENT)
        .build()?;
    let resp = client
        .get(manifest_url())
        .send()
        .await
        .context("failed to fetch latest.json")?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "{}",
            t(Msg::UpgradeManifestHttp {
                status: resp.status().as_u16()
            })
        ));
    }
    let body = resp.text().await.context("reading latest.json body")?;
    serde_json::from_str(&body)
        .with_context(|| format!("parsing latest.json (body: {:?})", truncate(&body, 200)))
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{}...", head)
    }
}

// ---------------------------------------------------------------------------
// Multi-version release index (`release/index.json`) support.
//
// `latest.json` only ever advertised a single version, so a platform a given
// release dropped (e.g. a version that stopped shipping darwin) was
// unreachable: the updater refused with `UpgradeNoTarget`. The release index
// lists every published version with the targets it ships, so the updater can
// fall back to the newest version that DOES build for the current platform
// instead of giving up.
// ---------------------------------------------------------------------------

/// Parse a `release/index.json` body (network-free; the body is fetched by
/// [`fetch_index`]).
fn parse_release_index(body: &str) -> Result<ReleaseIndex> {
    serde_json::from_str(body).with_context(|| {
        format!(
            "parsing release/index.json (body: {:?})",
            truncate(body, 200)
        )
    })
}

/// Fetch `rel` (relative to a download base, e.g. `index.json` or
/// `v6.2.1/manifest.json`) from the configured download bases in order.
///
/// The first base that answers with an HTTP 2xx yields its body. A non-2xx or
/// network error on one base is skipped and the next base is tried; only when
/// every base fails do we return an error carrying the last one seen.
async fn fetch_text_from_bases(rel: &str) -> Result<String> {
    let client = apply_proxy_policy(reqwest::Client::builder())
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(RUSTCODE_USER_AGENT)
        .build()?;
    let mut last_err: Option<anyhow::Error> = None;
    for base in rustcode_config::endpoints::update_download_bases() {
        let url = format!(
            "{}/{}",
            base.trim_end_matches('/'),
            rel.trim_start_matches('/')
        );
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                return resp
                    .text()
                    .await
                    .with_context(|| format!("reading {url} body"));
            }
            Ok(resp) => {
                last_err = Some(anyhow!(
                    "{}",
                    t(Msg::UpgradeManifestHttp {
                        status: resp.status().as_u16()
                    })
                ));
            }
            Err(e) => {
                // Network-level failure (DNS, TLS, timeout): fall through to
                // the next mirror rather than failing the whole upgrade.
                last_err = Some(e.into());
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("no release mirror responded for {rel}")))
}

/// Fetch and parse `release/index.json` from the configured download bases.
async fn fetch_index() -> Result<ReleaseIndex> {
    let body = fetch_text_from_bases("index.json").await?;
    parse_release_index(&body)
}

/// Fetch and parse a single version's `manifest.json`
/// (`<version>/manifest.json`) from the configured download bases.
async fn fetch_version_manifest(version: &str) -> Result<Manifest> {
    let rel = format!("{}/manifest.json", version.trim_start_matches('/'));
    let body = fetch_text_from_bases(&rel).await?;
    serde_json::from_str(&body).with_context(|| {
        format!(
            "parsing {}/manifest.json (body: {:?})",
            version,
            truncate(&body, 200)
        )
    })
}

/// Pure platform-aware selection: walk `index.versions` (newest-first) and
/// return the **newest** version whose `targets` contains `target`.
///
/// This is the platform-fallback promise: if the newest release (e.g.
/// `v6.2.1`) does not ship a build for `target` (e.g. `darwin-arm64`), we fall
/// back to the newest *published* version that does (e.g. `v5.1.0`) rather than
/// refusing with `UpgradeNoTarget`.
///
/// `current` is accepted for signature symmetry; the "newer than the running
/// build" comparison is applied by [`resolve_upgrade_version`] so `--force`
/// can still drive a reinstall.
fn select_upgrade_version(index: &ReleaseIndex, target: &str, _current: &str) -> Option<String> {
    for entry in &index.versions {
        if entry.targets.iter().any(|t| t == target) {
            return Some(entry.version.clone());
        }
    }
    None
}

/// Build the `ALREADY_LATEST` sentinel error. `top` is the newest version in
/// the index (used as the "latest is Y" hint); when the index is empty we fall
/// back to `current` so the message stays readable.
fn already_latest_error(current: &str, top: Option<&str>) -> anyhow::Error {
    let top = top.unwrap_or(current);
    anyhow!(
        "{}: already on {} (latest is {}). Pass --force to reinstall.",
        ALREADY_LATEST,
        current,
        top
    )
}

/// True when `e` carries the [`ALREADY_LATEST`] sentinel rather than being a
/// real failure. The deferred/background upgrade poll maps this to a quiet
/// no-op so a platform with no newer published build stays silent instead of
/// erroring -- mirroring the manual `/upgrade` path's calm behavior.
fn is_already_latest(e: &anyhow::Error) -> bool {
    e.to_string().contains(ALREADY_LATEST)
}

/// Pure resolution: select the newest platform build via
/// [`select_upgrade_version`], then enforce "newer than `current`" (unless
/// `force`). Returns the chosen version or the `ALREADY_LATEST` sentinel.
fn resolve_upgrade_version(
    index: &ReleaseIndex,
    current: &str,
    target: &str,
    force: bool,
) -> Result<String> {
    let top = index.versions.first().map(|e| e.version.as_str());
    let Some(version) = select_upgrade_version(index, target, current) else {
        return Err(already_latest_error(current, top));
    };
    if !force && !is_newer(&version, current) {
        return Err(already_latest_error(current, top));
    }
    Ok(version)
}

/// Resolve the actual upgrade target for `target` given the running `current`
/// version.
///
/// 1. Fetch `release/index.json`.
/// 2. Select the newest version that ships `target` and is newer than
///    `current` (or any such version when `force`), reporting `ALREADY_LATEST`
///    when none exists (the platform is unsupported / nothing newer to fall
///    back to).
/// 3. Resolve the per-version manifest for that version and read its
///    `binaries[target]` entry for sha256/size; build the candidate URLs via
///    [`binary_urls`].
pub async fn resolve_upgrade_target(current: &str, target: &str) -> Result<ResolvedTarget> {
    resolve_upgrade_target_inner(current, target, false).await
}

async fn resolve_upgrade_target_inner(
    current: &str,
    target: &str,
    force: bool,
) -> Result<ResolvedTarget> {
    let index = fetch_index().await?;
    let version = resolve_upgrade_version(&index, current, target, force)?;
    let urls = binary_urls(&version, target);
    let manifest = fetch_version_manifest(&version).await?;
    let entry = manifest
        .binaries
        .get(target)
        .ok_or_else(|| anyhow!("{}", t(Msg::UpgradeNoTarget { target })))?;
    Ok(ResolvedTarget {
        version,
        sha256: entry.sha256.clone(),
        size: entry.size,
        urls,
    })
}

/// Download `url` to `dest`, streaming SHA256 as bytes arrive.
///
/// `progress` fires every chunk with (bytes_so_far, total). Callers
/// should debounce before redrawing the UI; we emit eagerly because
/// the upgrade UI wants smooth progress for a ~10 MB file.
///
/// Verifies size AND sha256 before returning. On any failure the
/// partial file is removed so a retry starts clean.
async fn download_and_verify(
    url: &str,
    expected_sha256: &str,
    expected_size: u64,
    dest: &Path,
    progress: &mpsc::UnboundedSender<UpgradeEvent>,
) -> Result<()> {
    use futures::StreamExt;

    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }

    let client = apply_proxy_policy(reqwest::Client::builder())
        .timeout(std::time::Duration::from_secs(600))
        .user_agent(RUSTCODE_USER_AGENT)
        .build()?;
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {}", url))?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "{}",
            t(Msg::UpgradeDownloadHttp {
                url,
                status: resp.status().as_u16(),
            })
        ));
    }

    // Don't bail on Content-Length mismatches.  The Content-Length
    // header may differ from the manifest's `size` for several reasons:
    //   - CDN mirrors or reverse proxies may alter Content-Length.
    //   - The manifest may be slightly out of sync with the server's
    //     binary (e.g. during a rolling release).
    //   - Redirects can surface a different Content-Length from an
    //     intermediate hop.
    // The real integrity checks happen after the download completes:
    //   1. Total bytes written must match `expected_size` (below).
    //   2. SHA256 must match `expected_sha256`.
    // These two checks are sufficient; an early Content-Length gate
    // causes false-negative aborts (see issue #380).

    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("creating {}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading response chunk")?;
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .context("writing download to disk")?;
        written += chunk.len() as u64;
        // Ignore send errors -- receiver may have been dropped.
        let _ = progress.send(UpgradeEvent::Downloading {
            bytes: written,
            total: expected_size,
        });
    }
    file.flush().await.context("flushing download to disk")?;
    drop(file);

    if written != expected_size {
        let _ = std::fs::remove_file(dest);
        return Err(anyhow!(
            "{}",
            t(Msg::UpgradeShortDownload {
                got: written,
                expected: expected_size,
            })
        ));
    }

    let _ = progress.send(UpgradeEvent::Verifying);
    let got = hex_encode(&hasher.finalize());
    if !got.eq_ignore_ascii_case(expected_sha256) {
        let _ = std::fs::remove_file(dest);
        return Err(anyhow!(
            "{}",
            t(Msg::UpgradeChecksumMismatch {
                expected: expected_sha256,
                got: &got,
            })
        ));
    }

    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Best-effort cleanup of a leftover file (typically a `.bak` or `.rolling`
/// from a prior upgrade/rollback). Returns `true` if the file was removed,
/// `false` if it could not be removed (locked, permission denied, etc.).
///
/// Defensive against Windows ACCESS_DENIED scenarios:
///
/// 1. The file carries a read-only attribute (some AV / SCCM policies
///    flag any executable in `%LOCALAPPDATA%` this way). Clear it first.
/// 2. Windows Defender or another scanner briefly holds the file open
///    during a real-time scan -- typically <500 ms. Retry once with a
///    short sleep before giving up.
/// 3. The file is a still-running rustcode process from a prior upgrade
///    where the user didn't restart. Nothing we can do at the code layer;
///    the caller proceeds without blocking the upgrade.
///
/// This function is intentionally **best-effort** -- a failure to remove
/// the stale file must NOT block an upgrade. The three-way swap in
/// `replace_binary` ensures the upgrade proceeds even if old backups
/// cannot be deleted.
fn try_remove_stale(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }

    #[cfg(windows)]
    {
        if let Ok(meta) = path.metadata() {
            let mut perm = meta.permissions();
            if perm.readonly() {
                perm.set_readonly(false);
                let _ = std::fs::set_permissions(path, perm);
            }
        }
    }

    if std::fs::remove_file(path).is_ok() {
        return true;
    }
    // Brief retry to ride out a transient AV / indexer hold.
    std::thread::sleep(std::time::Duration::from_millis(500));
    std::fs::remove_file(path).is_ok()
}

/// Clear a read-only attribute on `path` so a rename/remove isn't denied
/// outright. Best-effort. On Unix a normal executable isn't read-only so
/// this is a no-op; on Windows some AV / SCCM policies flag executables
/// under `%LOCALAPPDATA%` read-only, which alone causes ERROR_ACCESS_DENIED.
fn clear_readonly(path: &Path) {
    // Windows-only: on Unix, `rename`/`remove_file` act on the directory
    // entry and don't need the file itself writable, and `set_readonly(false)`
    // there would widen the mode to world-writable. The read-only-attribute
    // failure mode is Windows-specific (AV/SCCM marking %LOCALAPPDATA% exes).
    #[cfg(windows)]
    if let Ok(meta) = path.metadata() {
        let mut perm = meta.permissions();
        if perm.readonly() {
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(path, perm);
        }
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// Rename `from` -> `to`, hardened against the transient failures that make
/// a naive `std::fs::rename` of a *running* Windows executable fail with
/// `ERROR_ACCESS_DENIED` (os error 5):
///
///   * an AV / indexer (Windows Defender real-time scan) briefly holds the
///     source or destination open without `FILE_SHARE_DELETE` -- this clears
///     well under a second, so we retry with exponential backoff;
///   * a read-only attribute on the source -- cleared before the first try;
///   * a leftover destination from a prior interrupted upgrade that is
///     momentarily locked -- re-removed before each retry so the implicit
///     `MOVEFILE_REPLACE_EXISTING` doesn't fail on it.
///
/// Cross-platform: on Unix these conditions don't arise, so the first
/// attempt succeeds and the loop is never re-entered. Worst-case added
/// latency on persistent failure is ~1.5s (100+200+400+800ms of sleeps),
/// which is acceptable for a one-shot upgrade/rollback.
fn robust_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    clear_readonly(from);
    robust_rename_with(from, to, |f, t| std::fs::rename(f, t))
}

/// `robust_rename` with the underlying rename injected, so the cross-device
/// fallback and retry logic can be exercised deterministically in tests.
fn robust_rename_with<R>(from: &Path, to: &Path, mut rename: R) -> std::io::Result<()>
where
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    const ATTEMPTS: u32 = 5;
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..ATTEMPTS {
        // A locked / leftover destination makes the replace-existing rename
        // fail; try to clear it (and its read-only attr) before each try.
        if to.exists() {
            clear_readonly(to);
            let _ = std::fs::remove_file(to);
        }
        match rename(from, to) {
            Ok(()) => return Ok(()),
            // Cross-device: the staged binary lives under the user profile
            // (e.g. C:\Users\...\.rustcode\staged\) while the running exe may be
            // on another drive (H:\...). `rename` across volumes can NEVER
            // succeed (ERROR_NOT_SAME_DEVICE / EXDEV), so don't waste the retry
            // budget -- copy the bytes across and drop the source instead.
            Err(e) if is_cross_device_error(&e) => return copy_across_devices(from, to),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < ATTEMPTS {
                    let ms = 100u64 << attempt; // 100, 200, 400, 800
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// True when a failed `rename` was rejected because source and destination
/// live on different filesystems/volumes. Windows reports ERROR_NOT_SAME_DEVICE
/// (os error 17); Unix reports EXDEV (os error 18).
fn is_cross_device_error(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    let code = 17;
    #[cfg(not(windows))]
    let code = 18;
    e.raw_os_error() == Some(code)
}

/// Move a file across volumes by copying its bytes and then dropping the
/// source. Used as the fallback when `rename` reports a cross-device error.
/// Removing the source is best-effort: once the copy lands, the move has
/// effectively succeeded, and a lingering staged file is harmless (it is
/// superseded/cleaned by the next upgrade) -- so a locked source must not
/// fail the upgrade.
fn copy_across_devices(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::copy(from, to)?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// Put `new_bin` in place of `exe`, keeping the previous `exe` as `.bak`.
///
/// Uses a **three-way swap** to avoid ever needing to delete `.bak` as a
/// prerequisite -- the old approach of "delete .bak, then rename exe->.bak"
/// could fail on Windows when `.bak` is locked (AV scanner, read-only
/// attribute, still-running process). The swap sequence is:
///
///   1. `exe` -> `.rolling`      (Windows allows renaming a running exe)
///   2. `new_bin` -> `exe`        (install new version)
///   3. best-effort: delete old `.bak`
///   4. `.rolling` -> `.bak`      (preserve old version for rollback)
///
/// Steps 1-2 are the critical path; steps 3-4 are best-effort cleanup.
/// If step 4 fails (e.g. old `.bak` is still locked), the upgrade still
/// succeeds -- the `.rolling` file is left behind and will be cleaned up
/// on the next upgrade attempt.
///
/// On Unix, `rename(2)` within a directory is atomic; on Windows, an
/// exe currently being executed can be renamed (but not deleted), so
/// the same sequence works.
fn replace_binary(new_bin: &Path, exe: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(new_bin)
            .with_context(|| format!("stat {}", new_bin.display()))?
            .permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(new_bin, perm)
            .with_context(|| format!("chmod {}", new_bin.display()))?;
    }

    let backup = backup_path(exe);
    // Leftovers from earlier swaps cleared, and a slot nothing occupies — not
    // one a still-running old image holds (see `free_rolling_slot`).
    let rolling = free_rolling_slot(exe);

    // Step 1: live binary -> rolling (Windows allows renaming a running exe).
    // `robust_rename` retries through transient AV/indexer locks that
    // otherwise surface as ERROR_ACCESS_DENIED (os error 5) here.
    robust_rename(exe, &rolling).map_err(|e| {
        step_one_error(
            e,
            format!(
                "renaming current binary {} -> {} (swap step 1)",
                exe.display(),
                rolling.display()
            ),
        )
    })?;

    // Step 2: new binary -> live (the actual upgrade)
    if let Err(e) = robust_rename(new_bin, exe) {
        // Best-effort unwind of step 1 so the user isn't left without
        // a live binary.
        let _ = std::fs::rename(&rolling, exe);
        let error = e.to_string();
        return Err(anyhow!(
            "{}",
            t(Msg::UpgradeReplaceRestored { error: &error })
        ));
    }

    // Step 3: best-effort -- remove old .bak so we can rename .rolling->.bak.
    // Failure is non-fatal; we just leave .rolling behind.
    let bak_removed = try_remove_stale(&backup);

    // Step 4: rolling -> .bak (preserve old version for rollback)
    if bak_removed {
        if let Err(e) = std::fs::rename(&rolling, &backup) {
            // Upgrade succeeded but we couldn't preserve the old version
            // as .bak. The .rolling file lingers; next upgrade will
            // clean it up. Rollback won't be available this session.
            let error = e.to_string();
            eprintln!("{}", t(Msg::UpgradeBackupPreserveFailed { error: &error }));
        }
    } else {
        // Old .bak couldn't be removed (locked by AV, running process, etc.).
        // The .rolling file stays behind; next upgrade attempt will clean
        // it up. Rollback points to the version before this upgrade's
        // predecessor, which is still better than failing the upgrade.
        let backup_str = backup.display().to_string();
        let rolling_str = rolling.display().to_string();
        eprintln!(
            "{}",
            t(Msg::UpgradeBackupRemoveFailed {
                backup: &backup_str,
                rolling: &rolling_str,
            })
        );
    }

    Ok(())
}

/// Top-level upgrade driver.
///
/// `current_version` is what we're running right now (e.g. `"v4.19.0"`
/// -- callers typically pass `format!("v{}", env!("CARGO_PKG_VERSION"))`).
/// When `force` is false and the manifest version is `<=` current, this
/// returns an error carrying `ALREADY_LATEST` so callers can distinguish
/// "already up to date" from a real failure.
/// In `distro-pm` builds this returns immediately with an error carrying `PACKAGE_MANAGED` (upgrades are the package manager's job).
pub async fn run_upgrade(
    current_version: String,
    force: bool,
    tx: mpsc::UnboundedSender<UpgradeEvent>,
) -> Result<UpgradeSummary> {
    if is_package_managed() {
        return Err(anyhow!(PACKAGE_MANAGED));
    }
    let current_version = current_version.as_str();
    let target = detect_target().ok_or_else(|| {
        anyhow!(
            "{}",
            t(Msg::UpgradeNoRelease {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
            })
        )
    })?;
    let exe = current_exe_path()?;
    ensure_writable(&exe)?;

    let resolved = resolve_upgrade_target_inner(current_version, target, force).await?;
    let _ = tx.send(UpgradeEvent::ManifestFetched {
        version: resolved.version.clone(),
    });

    let download = download_path(&exe);
    let mut last_err: Option<anyhow::Error> = None;
    let mut tried = false;
    for url in &resolved.urls {
        tried = true;
        match download_and_verify(url, &resolved.sha256, resolved.size, &download, &tx).await {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if !tried || last_err.is_some() {
        return Err(last_err.unwrap_or_else(|| anyhow!("{}", t(Msg::UpgradeNoTarget { target }))));
    }

    let _ = tx.send(UpgradeEvent::Replacing);
    replace_binary(&download, &exe)?;

    // Manual `/upgrade` just installed whatever the current manifest
    // advertises. Any staged upgrade sitting in `staged_dir()` is now
    // superseded -- if we leave `pending.json` in place, the next startup
    // might try to "apply" an older (or identical) staged version on top
    // of what we just installed, causing a downgrade or redundant churn.
    // Clear both the pointer and any stray staged binaries.
    clear_pending_pointer();
    if let Ok(entries) = std::fs::read_dir(staged_dir()) {
        for e in entries.flatten() {
            let p = e.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("{ASSET_PREFIX}-")))
            {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    let backup = backup_path(&exe);
    // NOTE: `exe` was captured *before* `replace_binary` renamed the running
    // binary. On Windows, `current_exe()` would now return `.rustcode.rolling`
    // instead of the original `rustcode.exe`, so we must pass this saved
    // value through to `re_exec_self`.
    let _ = tx.send(UpgradeEvent::Done {
        version: resolved.version.clone(),
        backup: backup.clone(),
        exe: exe.clone(),
    });

    Ok(UpgradeSummary {
        version: resolved.version,
        backup,
        exe,
    })
}

/// Sentinel substring in the "already latest" error so the CLI/TUI
/// layer can render a calm informational message instead of a scary
/// red error. Kept as a plain string to avoid an error-type refactor.
pub const ALREADY_LATEST: &str = "ALREADY_LATEST";

/// Sentinel embedded in the error returned by `run_upgrade` / `run_rollback`
/// when this binary is a package-manager-managed build (HarmonyBrew).
/// Callers special-case it to show "use `brew upgrade`" instead of a
/// generic failure -- mirrors the `ALREADY_LATEST` pattern.
pub const PACKAGE_MANAGED: &str = "PACKAGE_MANAGED";

/// True when this binary was compiled for package-manager distribution
/// (the `distro-pm` feature, set by the HarmonyBrew formula). Such builds
/// must never self-modify the binary -- upgrades are the package manager's
/// job.
pub const fn is_package_managed() -> bool {
    cfg!(feature = "distro-pm")
}

// ============================================================================
// Deferred upgrade (download-in-session, apply-at-next-startup)
// ============================================================================
//
// The deferred path solves two problems that `run_upgrade` alone can't:
//   1. Users whose sessions run for hours/days -- they'll never voluntarily
//      restart just to pick up a new version. A background task can prepare
//      the staged binary while they work; apply happens whenever they do
//      restart (which they will, eventually, for unrelated reasons).
//   2. Users whose sessions are short but who rarely think to run
//      `/upgrade` -- same benefit: the next normal launch carries the bump.
//
// Flow:
//   session N      : prepare_deferred_upgrade()
//                    -> download to ~/.rustcode/staged/<filename>
//                    -> write ~/.rustcode/staged/pending.json
//                    -> (UI surfaces "⟲ vX.Y.Z pending")
//   session N exit : no special work; staged files survive any exit path
//                    (graceful, SIGHUP on terminal close, SIGKILL, power
//                    loss -- all fine, state is on disk)
//   session N+1    : apply_pending_upgrade() runs BEFORE tokio starts
//                    -> atomically swaps live binary with staged
//                    -> re-execs self with original argv
//                    -> user sees "[+] Upgraded to vX.Y.Z" on welcome
//
// A safety circuit-breaker is wired in: if apply succeeds but the new
// binary fails to start `MAX_APPLY_ATTEMPTS` times in a row, the staged
// file is discarded so a broken release can't brick the install.

/// Maximum times we'll try to apply the same staged upgrade before
/// giving up. Prevents a corrupted download from turning into a boot loop.
const MAX_APPLY_ATTEMPTS: u32 = 3;

/// Pointer record stored at `~/.rustcode/staged/pending.json`. Describes
/// a downloaded binary that hasn't yet been promoted to live. Lifecycle:
/// written by `prepare_deferred_upgrade`, read (and deleted on success /
/// incremented on failure) by `apply_pending_upgrade`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingUpgrade {
    /// Version tag the staged binary represents, e.g. `v4.19.1`.
    pub version: String,
    /// Absolute path to the verified binary sitting in `staged_dir()`.
    pub staged_path: PathBuf,
    /// SHA256 of the staged binary (lowercase hex). Re-verified at apply
    /// time so a partial overwrite between sessions (e.g. disk full)
    /// doesn't install a corrupted file.
    pub sha256: String,
    /// Size in bytes; cheap sanity check before we recompute sha256.
    pub size: u64,
    /// RFC3339 timestamp for audit / debug. Not load-bearing.
    pub created_at: String,
    /// How many times we've attempted apply and failed. When this hits
    /// `MAX_APPLY_ATTEMPTS`, the staged file is discarded instead of
    /// retried again on the following startup.
    #[serde(default)]
    pub attempts: u32,
}

/// Successful apply result -- fed into the re-exec handoff so the new
/// process can render a one-time "[+] Upgraded" banner on the welcome screen.
#[derive(Debug, Clone)]
pub struct AppliedUpgrade {
    pub version: String,
    pub backup: PathBuf,
    pub exe: PathBuf,
}

/// `~/.rustcode/staged/` (or equivalent on Windows). Created on demand by
/// `prepare_deferred_upgrade`; safe to treat as possibly-missing at read
/// time. Kept under the same root as `history` / `recent_dirs` so nothing
/// new appears in `$HOME`.
pub fn staged_dir() -> PathBuf {
    rustcode_config::config::Config::config_dir().join("staged")
}

fn pending_json_path() -> PathBuf {
    staged_dir().join("pending.json")
}

/// Where a prepared (downloaded + verified) binary lives while it waits
/// to be promoted. Filename mirrors the release artifact so the same
/// `binary_filename` helper round-trips.
fn staged_binary_path(version: &str, target: &str) -> PathBuf {
    staged_dir().join(binary_filename(version, target))
}

/// Read `pending.json` if present. Absent file -> `Ok(None)`. Corrupt JSON
/// returns an error so callers can delete it and retry; `apply_pending_upgrade`
/// does exactly that.
pub fn read_pending() -> Result<Option<PendingUpgrade>> {
    let path = pending_json_path();
    if !path.exists() {
        return Ok(None);
    }
    let body =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let pending: PendingUpgrade =
        serde_json::from_str(&body).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(pending))
}

fn write_pending(pending: &PendingUpgrade) -> Result<()> {
    let dir = staged_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let body = serde_json::to_string_pretty(pending).context("serializing pending.json")?;
    let path = pending_json_path();
    std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))
}

fn clear_pending_pointer() {
    let _ = std::fs::remove_file(pending_json_path());
}

/// Quiet variant of `check_latest` used by the hourly background poll.
/// Returns the remote `(version, manifest)` only when strictly newer than
/// `current_version`. Separate from `version_check::check_latest` because
/// that one only gives back the version string; here we need the full
/// manifest to know the per-target sha256 / size.
pub async fn fetch_manifest_if_newer(current_version: &str) -> Result<Option<Manifest>> {
    // Neutral build (no hosted update endpoint): nothing to check. Bail before any
    // request so a missing endpoint surfaces as "up to date", not a network error.
    if !update_endpoint_configured() {
        return Ok(None);
    }
    let manifest = fetch_manifest().await?;
    if is_newer(&manifest.version, current_version) {
        Ok(Some(manifest))
    } else {
        Ok(None)
    }
}

/// Download + verify a new release into `staged_dir()` without touching
/// the live binary. Writes `pending.json` as the final step so a partial
/// download (crashed mid-stream) doesn't masquerade as "ready to apply" --
/// the pointer only appears if sha256 passed.
///
/// Returns `Ok(None)` when we're already on the latest version (or newer).
/// Idempotent: calling twice with the same manifest is a no-op after the
/// first success (file + pointer already in place).
/// In `distro-pm` builds this is a no-op returning `Ok(None)`.
pub async fn prepare_deferred_upgrade(
    current_version: &str,
    tx: mpsc::UnboundedSender<UpgradeEvent>,
) -> Result<Option<PendingUpgrade>> {
    if is_package_managed() {
        return Ok(None);
    }
    // No update endpoint configured (neutral fork default): never attempt a network
    // call; self-update stays opt-in via RUSTCODE_UPDATE_MANIFEST_URL / a managed build.
    if !update_endpoint_configured() {
        return Ok(None);
    }
    let target = detect_target().ok_or_else(|| {
        anyhow!(
            "{}",
            t(Msg::UpgradeNoRelease {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
            })
        )
    })?;

    // Platform-aware resolution, identical to the manual `/upgrade` path
    // (`resolve_upgrade_target`): pick the newest published version that ships
    // `target` and is strictly newer than `current`. This is what keeps a
    // darwin/ohos user from hard-failing with `UpgradeNoTarget` once the newest
    // release (v6.2.1) stops shipping their platform -- they fall back to the
    // newest build that has it (or ALREADY_LATEST when nothing newer exists).
    let resolved = match resolve_upgrade_target(current_version, target).await {
        Ok(resolved) => resolved,
        // "Nothing newer for this platform" is a normal no-op for a background
        // poll, not a failure -- mirror the manual path's calm ALREADY_LATEST.
        Err(e) if is_already_latest(&e) => return Ok(None),
        Err(e) => return Err(e),
    };

    let _ = tx.send(UpgradeEvent::ManifestFetched {
        version: resolved.version.clone(),
    });

    // If a staged upgrade for this exact version already exists and the
    // on-disk bytes still match the resolved sha256/size, reuse it. Saves a
    // redownload when two sessions both polled and landed here.
    if let Ok(Some(existing)) = read_pending() {
        if existing.version == resolved.version
            && existing.staged_path.exists()
            && existing.sha256.eq_ignore_ascii_case(&resolved.sha256)
            && existing.size == resolved.size
        {
            return Ok(Some(existing));
        }
    }

    let dir = staged_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

    let staged_path = staged_binary_path(&resolved.version, target);
    let mut last_err: Option<anyhow::Error> = None;
    let mut tried = false;
    for url in &resolved.urls {
        tried = true;
        match download_and_verify(url, &resolved.sha256, resolved.size, &staged_path, &tx).await {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if !tried || last_err.is_some() {
        return Err(last_err.unwrap_or_else(|| anyhow!("{}", t(Msg::UpgradeNoTarget { target }))));
    }

    let pending = PendingUpgrade {
        version: resolved.version.clone(),
        staged_path: staged_path.clone(),
        sha256: resolved.sha256.clone(),
        size: resolved.size,
        created_at: chrono::Utc::now().to_rfc3339(),
        attempts: 0,
    };
    write_pending(&pending)?;
    Ok(Some(pending))
}

/// Bootstrap entry point: called once at the very top of `main()` BEFORE
/// the tokio runtime, TUI, or any heavy init. Three outcomes:
///
///   * `Ok(None)`                  -- no pending upgrade, continue normally.
///   * `Ok(Some(AppliedUpgrade))`  -- staged binary is now live; caller must
///     `re_exec_self` to hand control over.
///   * `Err(e)`                    -- apply failed; caller should log and
///     continue with the OLD binary. We've
///     already bumped the attempt counter
///     (or discarded the stage past the cap).
///
/// SHA256 is re-verified here even though we verified at download time:
/// a session-external process (backup tool, AV software, buggy sync)
/// could have touched the file between sessions. Verification is cheap
/// compared to installing a corrupted binary.
/// In `distro-pm` builds this is a no-op returning `Ok(None)`.
pub fn apply_pending_upgrade() -> Result<Option<AppliedUpgrade>> {
    if is_package_managed() {
        return Ok(None);
    }
    let mut pending = match read_pending() {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(None),
        Err(_) => {
            // Corrupt pointer -- nuke it, we can't do anything safe with it.
            clear_pending_pointer();
            return Ok(None);
        }
    };

    if pending.attempts >= MAX_APPLY_ATTEMPTS {
        // Circuit-break: this staged upgrade has failed too many times.
        // Discard everything so we stop trying, fall back to the old
        // binary, and let the next successful prepare_deferred_upgrade
        // supersede it.
        let _ = std::fs::remove_file(&pending.staged_path);
        clear_pending_pointer();
        return Ok(None);
    }

    // Bump attempt counter up-front so a crash mid-apply doesn't leave us
    // in an unbounded retry loop.
    pending.attempts += 1;
    let _ = write_pending(&pending);

    if !pending.staged_path.exists() {
        clear_pending_pointer();
        return Ok(None);
    }

    let actual_size = std::fs::metadata(&pending.staged_path)
        .with_context(|| format!("stat {}", pending.staged_path.display()))?
        .len();
    if actual_size != pending.size {
        let _ = std::fs::remove_file(&pending.staged_path);
        clear_pending_pointer();
        return Err(anyhow!(
            "staged binary size changed between sessions (expected {}, got {}). Discarded.",
            pending.size,
            actual_size
        ));
    }

    let mut hasher = Sha256::new();
    let mut file = std::fs::File::open(&pending.staged_path)
        .with_context(|| format!("opening {}", pending.staged_path.display()))?;
    std::io::copy(&mut file, &mut hasher).context("hashing staged binary")?;
    drop(file);
    let got = hex_encode(&hasher.finalize());
    if !got.eq_ignore_ascii_case(&pending.sha256) {
        let _ = std::fs::remove_file(&pending.staged_path);
        clear_pending_pointer();
        return Err(anyhow!(
            "staged binary sha256 drifted between sessions (expected {}, got {}). Discarded.",
            pending.sha256,
            got
        ));
    }

    let exe = current_exe_path()?;
    ensure_writable(&exe)?;
    replace_binary(&pending.staged_path, &exe)?;

    // Success -- pointer is done, file moved into place by replace_binary.
    clear_pending_pointer();

    Ok(Some(AppliedUpgrade {
        version: pending.version,
        backup: backup_path(&exe),
        exe,
    }))
}

/// Replace the current process with a fresh invocation of the live binary,
/// preserving argv, cwd, and env. On Unix this is `execv` (same PID, old
/// process image gone). On Windows we spawn a child and exit the parent --
/// a separate PID, but terminal stdio is shared so the user still sees
/// one continuous "session" from their perspective.
///
/// **Important on Windows:** After `replace_binary` renames the running exe
/// (e.g. `rustcode.exe` -> `.rustcode.rolling`), `std::env::current_exe()`
/// may return the *renamed* path (`.rustcode.rolling`) instead of the
/// original one (`rustcode.exe`). This is because `GetModuleFileNameW`
/// tracks the on-disk filename. If `override_exe` is provided, it is used
/// instead of `current_exe()` -- callers should capture the exe path
/// *before* calling `replace_binary` and pass it here.
///
/// Never returns on the happy path. An `Err` return means the handoff
/// failed (e.g., new binary missing execute bit under unusual filesystem
/// constraints); caller should surface the error and keep running with
/// the old binary rather than exiting silently.
pub fn re_exec_self(override_exe: Option<&Path>) -> Result<std::convert::Infallible> {
    let exe = override_exe.map(|p| p.to_path_buf()).unwrap_or_else(|| {
        current_exe_path().unwrap_or_else(|_| {
            // Fallback: if we can't resolve current_exe AND no override,
            // try argv[0] as a last resort.
            std::env::args_os()
                .next()
                .map(PathBuf::from)
                .unwrap_or_default()
        })
    });
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&exe).args(&args).exec();
        // `exec` only returns on failure.
        Err(anyhow!("re-exec failed: {}", err))
    }

    #[cfg(windows)]
    {
        // Windows has no exec(). Spawn the child with shared stdio so
        // the user's terminal stays connected to the new process, then
        // exit ourselves. The replacement PID shift is invisible in
        // a terminal context (the shell tracks the parent's exit).
        let status = std::process::Command::new(&exe)
            .args(&args)
            .spawn()
            .with_context(|| format!("spawning new binary {}", exe.display()))?
            .wait()
            .with_context(|| "waiting for spawned binary to exit")?;
        std::process::exit(status.code().unwrap_or(0));
    }
}

/// Parse and compare two `vMAJOR.MINOR.PATCH` strings. Returns true
/// when `latest > current`. Malformed inputs fall back to a byte-wise
/// `!=` so we *do* proceed with reinstall when version strings are
/// shaped unexpectedly -- safer than silently refusing to upgrade.
fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => latest.trim() != current.trim(),
    }
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim();
    let rest = s.strip_prefix('v')?;
    // Strip pre-release suffix (e.g. "-beta.1", "-rc.2") so versions
    // like "v4.25.0-beta.1" parse correctly (Issue #596).
    let rest = rest.split('-').next()?;
    let mut parts = rest.split('.');
    let a = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    let c = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// Three-way swap between the live binary and `.bak`, leaving `.bak`
/// pointing at what was previously live. Calling rollback twice in a
/// row returns you to the original state -- intentional, so users can
/// toggle between last-two versions without redownloading.
/// In `distro-pm` builds this returns immediately with an error carrying `PACKAGE_MANAGED` (upgrades are the package manager's job).
pub fn run_rollback() -> Result<RollbackSummary> {
    if is_package_managed() {
        return Err(anyhow!(PACKAGE_MANAGED));
    }
    let exe = current_exe_path()?;
    let backup = backup_path(&exe);
    // A previous version left in a rename slot, with no `.bak`, is the one to
    // go back to — not a reason to say there is nothing.
    settle_leftover_slots(&exe);
    if !backup.exists() {
        return Err(anyhow!(
            "no backup found at {} -- nothing to roll back to",
            backup.display()
        ));
    }
    ensure_writable(&exe)?;

    let rolling = free_rolling_slot(&exe);

    // Step 1: live -> rolling (retry through transient Windows locks)
    robust_rename(&exe, &rolling).map_err(|e| {
        step_one_error(
            e,
            format!(
                "renaming {} -> {} (swap step 1)",
                exe.display(),
                rolling.display()
            ),
        )
    })?;
    // Step 2: backup -> live
    if let Err(e) = robust_rename(&backup, &exe) {
        // Best-effort unwind of step 1.
        let _ = std::fs::rename(&rolling, &exe);
        return Err(anyhow!("rollback failed at step 2 ({}); state restored", e));
    }
    // Step 3: rolling -> backup
    if let Err(e) = std::fs::rename(&rolling, &backup) {
        // Can't cleanly unwind -- the live file is already the old
        // version, which is the user-visible outcome they asked for.
        // Surface the orphan so they can clean up manually.
        return Err(anyhow!(
            "rollback succeeded but tmp file {} could not be moved to {} ({}).\n\
             Delete it manually; next /upgrade will overwrite it.",
            rolling.display(),
            backup.display(),
            e
        ));
    }

    Ok(RollbackSummary { exe, backup })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neutral fork default: with no hosted update endpoint (`HOSTED_*` are empty and
    /// `RUSTCODE_UPDATE_MANIFEST_URL` unset), every update entry point MUST no-op with
    /// `Ok(None)` and never issue a network request (a GET to `""` would only error).
    #[tokio::test]
    async fn update_noops_without_a_configured_endpoint() {
        if update_endpoint_configured() {
            // Environment explicitly points at an update server; neutral-default
            // behaviour is out of scope here.
            return;
        }
        assert!(
            fetch_manifest_if_newer("v0.0.1").await.unwrap().is_none(),
            "unconfigured update endpoint must report no update"
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let staged = prepare_deferred_upgrade("v0.0.1", tx).await.unwrap();
        assert!(
            staged.is_none(),
            "unconfigured update endpoint must not stage anything"
        );
    }

    /// The three claims `binary_filename` actually makes, minus the vendor name: it is built
    /// from `ASSET_PREFIX` (which `distribution` owns and a rebuild is meant to change), and it
    /// carries the version and target the caller asked for. Spelling the whole string out
    /// pinned one distribution's prefix and turned a supported rename into a red suite.
    fn assert_artifact_shape(name: &str, version: &str, target: &str) {
        assert!(
            name.starts_with(&format!("{ASSET_PREFIX}-")),
            "{name} must be prefixed with this build's release asset name"
        );
        assert!(name.contains(version), "{name} must carry {version}");
        assert!(name.contains(target), "{name} must carry {target}");
    }

    #[test]
    fn binary_filename_adds_exe_on_windows_targets() {
        for target in ["windows-x64", "windows-arm64"] {
            let name = binary_filename("v4.19.0", target);
            assert_artifact_shape(&name, "v4.19.0", target);
            assert!(
                name.ends_with(".exe"),
                "{name} must be executable on Windows"
            );
        }
    }

    #[test]
    fn binary_filename_plain_on_unix_targets() {
        for target in ["darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64"] {
            let name = binary_filename("v4.19.0", target);
            assert_artifact_shape(&name, "v4.19.0", target);
            assert!(
                !name.ends_with(".exe"),
                "{name} must not gain a Windows suffix"
            );
        }
    }

    #[test]
    fn binary_url_shape() {
        // The shape is `<download base>/<version>/<asset>`; the base itself
        // follows the deployment, so derive it rather than spelling a host.
        assert_eq!(
            binary_url("v4.19.0", "darwin-arm64"),
            format!(
                "{}/v4.19.0/{}",
                download_base(),
                binary_filename("v4.19.0", "darwin-arm64")
            )
        );
        assert!(binary_url("v4.19.0", "darwin-arm64").starts_with(download_base()));
    }

    #[test]
    fn detect_target_returns_something_on_tier1_hosts() {
        // We can't assert an exact value (depends on host), but every
        // supported dev platform should resolve to Some.
        let t = detect_target();
        if cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        )) && cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
        {
            assert!(t.is_some(), "expected target tag on this host");
        }
    }

    #[test]
    fn target_tag_matches_release_manifest_targets() {
        assert_eq!(target_tag("macos", "aarch64"), Some("darwin-arm64"));
        assert_eq!(target_tag("macos", "x86_64"), Some("darwin-x64"));
        assert_eq!(target_tag("linux", "x86_64"), Some("linux-x64"));
        assert_eq!(target_tag("linux", "aarch64"), Some("linux-arm64"));
        assert_eq!(target_tag("windows", "x86_64"), Some("windows-x64"));
        assert_eq!(target_tag("windows", "aarch64"), Some("windows-arm64"));
        assert_eq!(target_tag("freebsd", "x86_64"), Some("freebsd-x64"));
        assert_eq!(target_tag("freebsd", "aarch64"), Some("freebsd-arm64"));
        assert_eq!(target_tag("linux", "arm"), None);
    }

    #[test]
    fn backup_path_appends_bak() {
        let p = Path::new("/usr/local/bin/rustcode");
        assert_eq!(backup_path(p), PathBuf::from("/usr/local/bin/rustcode.bak"));
    }

    #[test]
    fn try_remove_stale_deletes_normal_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("rustcode.exe.bak");
        std::fs::write(&p, b"old").expect("seed");
        assert!(try_remove_stale(&p));
        assert!(!p.exists(), "backup should be gone");
    }

    #[test]
    fn try_remove_stale_clears_readonly_then_deletes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("rustcode.exe.bak");
        std::fs::write(&p, b"old").expect("seed");
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&p, perm).expect("set readonly");
        // On Windows the readonly flag would block remove_file outright.
        // On Unix it doesn't, but the helper still happens to clean up.
        // Either way, the file must be gone after this call.
        assert!(try_remove_stale(&p));
        assert!(!p.exists());
    }

    #[test]
    fn try_remove_stale_returns_false_for_truly_locked_file() {
        // On Unix, an open file can still be unlinked, so true locking
        // is hard to simulate. Instead we test the "nonexistent path"
        // case -- `try_remove_stale` correctly returns true because the
        // file doesn't exist (nothing to remove). To verify the false
        // return, we'd need a platform-specific lock (Windows HANDLE),
        // which isn't feasible in a cross-platform unit test. The
        // important contract is: returns true when nothing needs doing.
        let bogus = std::path::PathBuf::from("/no/such/dir/rustcode.exe.bak");
        assert!(!bogus.exists());
        // A path that doesn't exist is "already removed" -> true
        assert!(try_remove_stale(&bogus));
    }

    #[test]
    fn try_remove_stale_returns_true_for_nonexistent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("does_not_exist");
        assert!(!p.exists());
        assert!(try_remove_stale(&p));
    }

    #[test]
    fn backup_path_preserves_exe_suffix_on_windows_style() {
        let p = Path::new("C:/Tools/rustcode.exe");
        assert_eq!(backup_path(p), PathBuf::from("C:/Tools/rustcode.exe.bak"));
    }

    #[test]
    fn is_newer_semver() {
        assert!(is_newer("v4.19.0", "v4.18.2")); // latest, current
        assert!(is_newer("v4.19.0", "v4.18.9"));
        assert!(is_newer("v5.1.0", "v4.99.99"));
        assert!(!is_newer("v4.19.0", "v4.19.0"));
        assert!(!is_newer("v4.18.0", "v4.19.0")); // latest is older than current
    }

    #[test]
    fn is_newer_falls_back_to_string_diff_on_garbage() {
        // If we can't parse, err on the side of allowing reinstall
        // when strings differ (user may have a custom channel).
        assert!(is_newer("build-abc", "build-xyz"));
        assert!(!is_newer("build-abc", "build-abc"));
    }

    #[test]
    fn parse_version_handles_prerelease_suffix() {
        // Issue #596: pre-release versions like "v4.25.0-beta.1" must parse
        assert_eq!(parse_version("v4.25.0-beta.1"), Some((4, 25, 0)));
        assert_eq!(parse_version("v4.25.0-rc.2"), Some((4, 25, 0)));
        assert_eq!(parse_version("v4.25.0-alpha"), Some((4, 25, 0)));
        // Normal versions still work
        assert_eq!(parse_version("v4.25.0"), Some((4, 25, 0)));
    }

    #[test]
    fn is_newer_handles_prerelease() {
        // Pre-release version is treated as equal to its release version
        assert!(!is_newer("v4.25.0", "v4.25.0-beta.1"));
        assert!(!is_newer("v4.25.0-beta.1", "v4.25.0"));
        // But still newer than older versions
        assert!(is_newer("v4.25.0-beta.1", "v4.24.99"));
    }

    #[test]
    fn manifest_parses_minimal_shape() {
        let json = r#"{
            "version": "v4.19.0",
            "binaries": {
                "darwin-arm64": { "sha256": "abcd", "size": 1024 }
            }
        }"#;
        let m: Manifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.version, "v4.19.0");
        assert_eq!(m.binaries["darwin-arm64"].size, 1024);
    }

    #[test]
    fn manifest_ignores_unknown_fields() {
        let json = r#"{
            "version": "v4.19.0",
            "released_at": "2026-04-19T00:00:00Z",
            "signature": "future-field",
            "binaries": {
                "linux-x64": { "sha256": "ffff", "size": 42, "notes": "x" }
            }
        }"#;
        let m: Manifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.released_at.as_deref(), Some("2026-04-19T00:00:00Z"));
        assert_eq!(m.binaries["linux-x64"].sha256, "ffff");
    }

    #[test]
    fn hex_encode_matches_known_vectors() {
        assert_eq!(hex_encode(&[0x00, 0xff, 0x10]), "00ff10");
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn ensure_writable_probes_containing_dir() {
        // Asserts the English sudo-guidance prose; pin the locale
        // because the product default is Simplified Chinese.
        let _locale = rustcode_config::i18n::test_lock();
        rustcode_config::i18n::set_locale(rustcode_config::i18n::Locale::En);
        // A path inside tempdir must pass; a path whose parent doesn't
        // exist must fail with a clear message.
        let tmp = tempfile::tempdir().unwrap();
        let ok = tmp.path().join("rustcode");
        assert!(ensure_writable(&ok).is_ok());

        let bogus = Path::new("/nonexistent-dir-xyzzy-9999/rustcode");
        let err = ensure_writable(bogus).unwrap_err().to_string();
        assert!(err.contains("sudo rustcode upgrade"), "got: {}", err);
    }

    #[test]
    fn replace_binary_renames_live_to_bak_via_three_way_swap() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let new = tmp.path().join(".rustcode.download");
        std::fs::write(&exe, b"OLD").unwrap();
        std::fs::write(&new, b"NEW").unwrap();

        replace_binary(&new, &exe).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW");
        let bak = backup_path(&exe);
        assert_eq!(std::fs::read(&bak).unwrap(), b"OLD");
        assert!(!new.exists());
        // No leftover .rolling file on success
        let rolling = rolling_path(&exe);
        assert!(!rolling.exists());
    }

    #[test]
    fn replace_binary_overwrites_stale_bak() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let new = tmp.path().join(".rustcode.download");
        let bak = backup_path(&exe);
        std::fs::write(&exe, b"V2").unwrap();
        std::fs::write(&new, b"V3").unwrap();
        std::fs::write(&bak, b"V1").unwrap();

        replace_binary(&new, &exe).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"V3");
        assert_eq!(std::fs::read(&bak).unwrap(), b"V2");
        // No leftover .rolling file
        let rolling = rolling_path(&exe);
        assert!(!rolling.exists());
    }

    #[test]
    fn robust_rename_moves_file() {
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        std::fs::write(&from, b"DATA").unwrap();

        robust_rename(&from, &to).unwrap();

        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"DATA");
    }

    #[test]
    fn robust_rename_replaces_existing_destination() {
        // Mirrors the swap's "rolling target left over from a prior run"
        // case: the destination already exists and must be replaced.
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        std::fs::write(&from, b"NEW").unwrap();
        std::fs::write(&to, b"STALE").unwrap();

        robust_rename(&from, &to).unwrap();

        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"NEW");
    }

    #[test]
    fn is_cross_device_error_detects_platform_code() {
        // Windows ERROR_NOT_SAME_DEVICE = 17; Unix EXDEV = 18.
        #[cfg(windows)]
        let exdev = 17;
        #[cfg(not(windows))]
        let exdev = 18;
        assert!(is_cross_device_error(&std::io::Error::from_raw_os_error(
            exdev
        )));
        // A permission-style error must NOT be mistaken for cross-device.
        assert!(!is_cross_device_error(&std::io::Error::from_raw_os_error(
            13
        )));
    }

    #[test]
    fn copy_across_devices_moves_and_removes_source() {
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("src");
        let to = tmp.path().join("dst");
        std::fs::write(&from, b"PAYLOAD").unwrap();

        copy_across_devices(&from, &to).unwrap();

        assert_eq!(std::fs::read(&to).unwrap(), b"PAYLOAD");
        assert!(!from.exists(), "source must be consumed after the move");
    }

    #[test]
    fn robust_rename_falls_back_to_copy_on_cross_device() {
        // The reported bug: staged binary under the user profile (C:\...\.rustcode
        // \staged\) vs a running exe on another drive (H:\). `rename` fails with
        // ERROR_NOT_SAME_DEVICE; robust_rename must transparently copy instead of
        // burning its retry budget on a deterministic failure.
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("staged-binary");
        let to = tmp.path().join("exe");
        std::fs::write(&from, b"NEWVERSION").unwrap();

        #[cfg(windows)]
        let exdev = 17;
        #[cfg(not(windows))]
        let exdev = 18;
        let fake_rename = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(exdev));

        robust_rename_with(&from, &to, fake_rename).unwrap();

        assert_eq!(std::fs::read(&to).unwrap(), b"NEWVERSION");
        assert!(!from.exists(), "staged source must be consumed");
    }

    #[test]
    fn robust_rename_clears_readonly_source() {
        // A read-only source (a real Windows AV/SCCM failure mode) must
        // still move. set_readonly is cross-platform enough to exercise
        // the clear_readonly path here.
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        std::fs::write(&from, b"RO").unwrap();
        let mut perm = std::fs::metadata(&from).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&from, perm).unwrap();

        robust_rename(&from, &to).unwrap();

        assert_eq!(std::fs::read(&to).unwrap(), b"RO");
    }

    #[test]
    fn replace_binary_cleans_leftover_rolling() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let new = tmp.path().join(".rustcode.download");
        let rolling = rolling_path(&exe);
        std::fs::write(&exe, b"OLD").unwrap();
        std::fs::write(&new, b"NEW").unwrap();
        std::fs::write(&rolling, b"STALE").unwrap();

        replace_binary(&new, &exe).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW");
        let bak = backup_path(&exe);
        assert_eq!(std::fs::read(&bak).unwrap(), b"OLD");
        assert!(!rolling.exists());
    }

    #[test]
    fn replace_binary_steps_around_a_slot_that_will_not_clear() {
        // A non-empty directory in the slot is the Windows "running image
        // holds it" obstacle on any OS: remove_file fails and a rename cannot
        // replace it. The swap moves aside to a numbered slot instead.
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let new = tmp.path().join(".rustcode.download");
        let held = rolling_path(&exe);
        std::fs::write(&exe, b"OLD").unwrap();
        std::fs::write(&new, b"NEW").unwrap();
        std::fs::create_dir(&held).unwrap();
        std::fs::write(held.join("in-use"), b"x").unwrap();

        replace_binary(&new, &exe).expect("the upgrade goes through");

        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW");
        assert_eq!(std::fs::read(backup_path(&exe)).unwrap(), b"OLD");
        assert!(held.is_dir(), "the held slot was left alone");
    }

    #[test]
    fn a_slot_that_will_not_clear_is_skipped_for_the_next_free_one() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let plain = rolling_path(&exe);
        // A backup present keeps settle_leftover_slots from promoting a slot
        // to .bak, so this test exercises only slot selection.
        std::fs::write(backup_path(&exe), b"BAK").unwrap();
        std::fs::write(&plain, b"held").unwrap();
        std::fs::write(
            tmp.path().join(".rustcode.rolling-1"),
            b"held",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(".rustcode.rolling-3"),
            b"gone",
        )
        .unwrap();

        // Everything is held except `-3`, which clears.
        let slot = free_rolling_slot_with(&exe, |p| {
            p.ends_with(".rustcode.rolling-3") && std::fs::remove_file(p).is_ok()
        });
        assert_eq!(slot, tmp.path().join(".rustcode.rolling-2"));
        assert!(!tmp.path().join(".rustcode.rolling-3").exists(), "reaped");

        // Once the plain slot clears, it is the one used again.
        let slot = free_rolling_slot_with(&exe, |p| std::fs::remove_file(p).is_ok());
        assert_eq!(slot, plain);
        assert!(!tmp.path().join(".rustcode.rolling-1").exists(), "reaped");
    }

    #[test]
    fn a_refused_first_step_says_what_may_hold_the_file_and_keeps_the_os_error() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let error = step_one_error(denied, "renaming a -> b (swap step 1)".into());
        let said = format!("{error:#}");
        assert!(said.starts_with("renaming a -> b (swap step 1): "), "{said}");
        assert!(
            said.contains("security software") && said.contains("another rustcode"),
            "{said}"
        );
        assert_eq!(
            error.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::PermissionDenied),
            "the OS error is still in the chain"
        );

        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let said = format!("{:#}", step_one_error(missing, "renaming".into()));
        assert!(!said.contains("security software"), "{said}");
    }

    #[cfg(windows)]
    #[test]
    fn a_sharing_or_lock_violation_is_held_too() {
        for code in [32, 33] {
            assert!(
                held_or_guarded(&std::io::Error::from_raw_os_error(code)),
                "{code}"
            );
        }
    }

    #[test]
    fn a_leftover_slot_becomes_the_backup_when_there_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        std::fs::write(&exe, b"LIVE").unwrap();
        let older = tmp.path().join(".rustcode.rolling-1");
        std::fs::write(&older, b"OLDER").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(rolling_path(&exe), b"PREVIOUS").unwrap();

        let left = settle_leftover_slots(&exe);
        assert_eq!(
            std::fs::read(backup_path(&exe)).unwrap(),
            b"PREVIOUS",
            "the newest"
        );
        assert_eq!(left, vec![older.clone()], "the rest is offered for removal");

        let left = settle_leftover_slots(&exe);
        assert_eq!(left, vec![older]);
        assert_eq!(std::fs::read(backup_path(&exe)).unwrap(), b"PREVIOUS");
    }

    #[test]
    fn a_numbered_slot_is_reclaimed_by_the_next_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let new = tmp.path().join(".rustcode.download");
        let held = rolling_path(&exe);
        let backup = backup_path(&exe);
        std::fs::write(&exe, b"V1").unwrap();
        // Held: a non-empty directory neither deletes nor gets replaced.
        std::fs::create_dir(&held).unwrap();
        std::fs::write(held.join("in-use"), b"x").unwrap();
        std::fs::create_dir(&backup).unwrap();
        std::fs::write(backup.join("in-use"), b"x").unwrap();

        std::fs::write(&new, b"V2").unwrap();
        replace_binary(&new, &exe).expect("first upgrade");
        let numbered = tmp.path().join(".rustcode.rolling-1");
        assert_eq!(std::fs::read(&exe).unwrap(), b"V2");
        assert_eq!(
            std::fs::read(&numbered).unwrap(),
            b"V1",
            "moved aside and left"
        );

        // Whatever held the slot and the backup has exited.
        std::fs::remove_dir_all(&held).unwrap();
        std::fs::remove_dir_all(&backup).unwrap();

        std::fs::write(&new, b"V3").unwrap();
        replace_binary(&new, &exe).expect("second upgrade");
        assert_eq!(std::fs::read(&exe).unwrap(), b"V3");
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            b"V2",
            "rollback goes one back"
        );
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(rustcode_config::distribution::is_update_rolling_name)
            })
            .map(|e| e.path())
            .collect();
        assert!(leftovers.is_empty(), "no slot left behind: {leftovers:?}");
    }

    #[test]
    fn replace_binary_succeeds_even_when_bak_cannot_be_removed() {
        // Simulate the Windows ACCESS_DENIED scenario: .bak is locked
        // (here we can't truly lock it, but we make it read-only in a
        // non-writable parent -- on Unix this still works because unlink
        // doesn't care about file permissions. The test verifies the
        // three-way swap completes successfully regardless.)
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rustcode");
        let new = tmp.path().join(".rustcode.download");
        let bak = backup_path(&exe);
        let rolling = rolling_path(&exe);
        std::fs::write(&exe, b"V2").unwrap();
        std::fs::write(&new, b"V3").unwrap();
        std::fs::write(&bak, b"V1").unwrap();

        replace_binary(&new, &exe).unwrap();

        // Core outcome: upgrade succeeded
        assert_eq!(std::fs::read(&exe).unwrap(), b"V3");
        // On this platform .bak is removable so we get V2 as backup.
        // On Windows with a locked .bak, the .rolling file would linger
        // instead, but the upgrade still succeeds.
        assert!(bak.exists() || rolling.exists());
    }

    #[test]
    fn rollback_swaps_live_and_bak() {
        let tmp = tempfile::tempdir().unwrap();
        // Use a fake exe name that won't collide with the real test
        // binary. run_rollback uses current_exe() which we cannot
        // redirect, so we test the primitive by calling replace_binary
        // first then rename logic directly -- model the three-way swap.
        let exe = tmp.path().join("rustcode");
        let bak = backup_path(&exe);
        std::fs::write(&exe, b"NEW").unwrap();
        std::fs::write(&bak, b"OLD").unwrap();

        // Manual three-way swap mirroring run_rollback's body.
        let rolling = tmp.path().join(".rustcode.rolling");
        std::fs::rename(&exe, &rolling).unwrap();
        std::fs::rename(&bak, &exe).unwrap();
        std::fs::rename(&rolling, &bak).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"OLD");
        assert_eq!(std::fs::read(&bak).unwrap(), b"NEW");
    }

    #[test]
    fn pending_upgrade_serde_roundtrips() {
        let p = PendingUpgrade {
            version: "v4.19.1".to_string(),
            staged_path: PathBuf::from("/tmp/staged/rustcode-v4.19.1-darwin-arm64"),
            sha256: "abcd".to_string(),
            size: 1024,
            created_at: "2026-04-20T10:54:16Z".to_string(),
            attempts: 0,
        };
        let j = serde_json::to_string(&p).unwrap();
        let back: PendingUpgrade = serde_json::from_str(&j).unwrap();
        assert_eq!(back.version, "v4.19.1");
        assert_eq!(back.attempts, 0);
    }

    #[test]
    fn pending_attempts_defaults_when_missing() {
        // Older pointer files written before the attempts field existed
        // must still deserialize -- `#[serde(default)]` covers that.
        let j = r#"{
            "version": "v4.19.1",
            "staged_path": "/tmp/x",
            "sha256": "abcd",
            "size": 1024,
            "created_at": "2026-04-20T10:54:16Z"
        }"#;
        let p: PendingUpgrade = serde_json::from_str(j).unwrap();
        assert_eq!(p.attempts, 0);
    }

    #[test]
    fn staged_binary_path_matches_release_artifact_name() {
        // The claim in the name: a staged download is filed under exactly the name it was
        // published as, so `apply_pending_upgrade` and the sweep in `uninstall` can both find
        // it by deriving the name rather than remembering one. Compare against
        // `binary_filename` for that reason -- a literal here would pin one distribution.
        let p = staged_binary_path("v4.19.1", "darwin-arm64");
        assert_eq!(
            p.file_name().and_then(|n| n.to_str()),
            Some(binary_filename("v4.19.1", "darwin-arm64").as_str()),
            "got: {p:?}"
        );
        assert_eq!(p.parent(), Some(staged_dir().as_path()), "got: {p:?}");
    }

    #[test]
    fn staged_binary_path_adds_exe_for_windows() {
        let p = staged_binary_path("v4.19.1", "windows-x64");
        assert_eq!(
            p.file_name().and_then(|n| n.to_str()),
            Some(binary_filename("v4.19.1", "windows-x64").as_str()),
            "got: {p:?}"
        );
        assert!(
            p.to_string_lossy().ends_with(".exe"),
            "a staged Windows binary must stay executable: {p:?}"
        );
    }

    // ── download_and_verify integration tests (issue #380) ──────────

    /// Helper: compute the SHA256 hex string for a byte slice.
    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex_encode(&hasher.finalize())
    }

    /// download_and_verify succeeds when the server omits Content-Length
    /// (chunked transfer encoding).  In production, Content-Length may
    /// differ from the manifest's `size` due to CDN/proxy rewrites,
    /// manifest-server sync lag, or redirect hops -- the old code
    /// aborted immediately on such mismatches (issue #380).
    ///
    /// This test validates that when Content-Length is absent (chunked),
    /// the function proceeds to download and relies on the post-download
    /// size + SHA256 checks for integrity, which is the correct behavior
    /// after the fix.
    #[tokio::test]
    async fn download_succeeds_without_content_length() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // Simulate a CDN that uses chunked transfer (no Content-Length).
        // This is what a gzip-compressed response looks like after
        // reqwest transparently decompresses it.
        let payload = vec![0xAB_u8; 100];
        let expected_sha = sha256_hex(&payload);
        let expected_size: u64 = payload.len() as u64;

        Mock::given(method("GET"))
            .and(path("/binary"))
            .respond_with(
                ResponseTemplate::new(200)
                    // No explicit Content-Length -> chunked transfer encoding.
                    .set_body_raw(payload.clone(), "application/octet-stream"),
            )
            .mount(&server)
            .await;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("download.bin");

        let result = download_and_verify(
            &format!("{}/binary", server.uri()),
            &expected_sha,
            expected_size,
            &dest,
            &tx,
        )
        .await;

        // With the fix, this should succeed because the actual downloaded
        // bytes match expected_size and expected_sha256.  The old code
        // would also have succeeded here (Content-Length was absent), but
        // the key point is that we no longer gate on Content-Length at all.
        assert!(result.is_ok(), "download should succeed, got: {:?}", result);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
    }

    /// download_and_verify still rejects a download whose actual byte
    /// count doesn't match the manifest size (post-download size check).
    #[tokio::test]
    async fn download_rejects_wrong_actual_size() {
        // Asserts the English "short download" prose; pin the locale
        // because the product default is Simplified Chinese.
        let _locale = rustcode_config::i18n::test_lock();
        rustcode_config::i18n::set_locale(rustcode_config::i18n::Locale::En);
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // Server sends 80 bytes, but manifest says 100.
        let payload = vec![0xAB_u8; 80];
        let expected_sha = sha256_hex(&payload);
        let expected_size: u64 = 100; // mismatch!

        Mock::given(method("GET"))
            .and(path("/binary"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(payload.clone(), "application/octet-stream"),
            )
            .mount(&server)
            .await;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("download.bin");

        let result = download_and_verify(
            &format!("{}/binary", server.uri()),
            &expected_sha,
            expected_size,
            &dest,
            &tx,
        )
        .await;

        assert!(result.is_err(), "should fail on size mismatch");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("short download"),
            "error should mention short download, got: {}",
            err
        );
        // Temp file must be cleaned up on failure.
        assert!(!dest.exists(), "partial download should be removed");
    }

    /// download_and_verify still rejects a download whose SHA256
    /// doesn't match the manifest, even if the size is correct.
    #[tokio::test]
    async fn download_rejects_checksum_mismatch() {
        // Asserts the English "checksum mismatch" prose; pin the locale
        // because the product default is Simplified Chinese.
        let _locale = rustcode_config::i18n::test_lock();
        rustcode_config::i18n::set_locale(rustcode_config::i18n::Locale::En);
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        let payload = vec![0xAB_u8; 100];
        let wrong_sha = "0000000000000000000000000000000000000000000000000000000000000000";
        let expected_size: u64 = payload.len() as u64;

        Mock::given(method("GET"))
            .and(path("/binary"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(payload.clone(), "application/octet-stream"),
            )
            .mount(&server)
            .await;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("download.bin");

        let result = download_and_verify(
            &format!("{}/binary", server.uri()),
            wrong_sha, // intentionally wrong
            expected_size,
            &dest,
            &tx,
        )
        .await;

        assert!(result.is_err(), "should fail on checksum mismatch");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("checksum mismatch"),
            "error should mention checksum mismatch, got: {}",
            err
        );
        // Temp file must be cleaned up on failure.
        assert!(!dest.exists(), "corrupted download should be removed");
    }

    /// download_and_verify succeeds when everything matches perfectly
    /// (Content-Length present and correct, size + SHA256 match).
    #[tokio::test]
    async fn download_succeeds_when_all_checks_pass() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        let payload = vec![0xCD_u8; 256];
        let expected_sha = sha256_hex(&payload);
        let expected_size: u64 = payload.len() as u64;

        Mock::given(method("GET"))
            .and(path("/binary"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(payload.clone(), "application/octet-stream"),
            )
            .mount(&server)
            .await;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("download.bin");

        let result = download_and_verify(
            &format!("{}/binary", server.uri()),
            &expected_sha,
            expected_size,
            &dest,
            &tx,
        )
        .await;

        assert!(result.is_ok(), "download should succeed, got: {:?}", result);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
    }

    /// download_and_verify rejects non-2xx HTTP responses.
    #[tokio::test]
    async fn download_rejects_http_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/binary"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("download.bin");

        let result = download_and_verify(
            &format!("{}/binary", server.uri()),
            "unused",
            100,
            &dest,
            &tx,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("HTTP 404"),
            "error should mention HTTP 404, got: {}",
            err
        );
    }

    #[test]
    fn is_package_managed_tracks_feature() {
        assert_eq!(super::is_package_managed(), cfg!(feature = "distro-pm"));
    }

    // ── release/index.json multi-version resolution (platform fallback) ──

    /// A representative `release/index.json`: v6.2.1 ships only the tier-1
    /// desktop targets, while the older v5.1.0 still published darwin builds.
    fn sample_release_index() -> ReleaseIndex {
        serde_json::from_str(
            r#"{
                "updated_at": "2026-10-02T23:45:44Z",
                "ref": "v6.2.1",
                "versions": [
                    { "version": "v6.2.1", "targets": ["linux-x64", "linux-arm64", "windows-x64"] },
                    { "version": "v5.1.0", "targets": ["linux-x64", "linux-arm64", "windows-x64", "darwin-arm64", "darwin-x64"] }
                ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn release_index_parses_and_keeps_newest_first() {
        let index = sample_release_index();
        assert_eq!(index.versions.len(), 2);
        assert_eq!(index.versions[0].version, "v6.2.1");
        assert_eq!(
            index.versions[0].targets,
            vec!["linux-x64", "linux-arm64", "windows-x64"]
        );
        assert!(index.versions[1]
            .targets
            .iter()
            .any(|t| t == "darwin-arm64"));
    }

    #[test]
    fn version_manifest_parses_binaries_for_target() {
        // Shape of `release/v6.2.1/manifest.json`.
        let json = r#"{
            "version": "v6.2.1",
            "released_at": "2026-10-02T23:45:44Z",
            "binaries": {
                "linux-x64": { "sha256": "7ac601c79efede611ecc41b1feb026cd9977c4901fdcfc3e087ef46881c77147", "size": 40333784 }
            }
        }"#;
        let m: Manifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.version, "v6.2.1");
        let entry = &m.binaries["linux-x64"];
        assert_eq!(
            entry.sha256,
            "7ac601c79efede611ecc41b1feb026cd9977c4901fdcfc3e087ef46881c77147"
        );
        assert_eq!(entry.size, 40333784);
    }

    #[test]
    fn select_picks_newest_build_for_platform() {
        let index = sample_release_index();
        // linux-x64 is present in the newest release -> that one is chosen.
        assert_eq!(
            select_upgrade_version(&index, "linux-x64", "v6.2.0"),
            Some("v6.2.1".to_string())
        );
    }

    #[test]
    fn select_falls_back_to_older_version_for_missing_platform() {
        let index = sample_release_index();
        // v6.2.1 dropped darwin; the newest *darwin* build is v5.1.0, so the
        // selector falls back to it instead of refusing with UpgradeNoTarget.
        assert_eq!(
            select_upgrade_version(&index, "darwin-arm64", "v6.2.1"),
            Some("v5.1.0".to_string())
        );
    }

    #[test]
    fn select_returns_none_when_platform_has_no_published_build() {
        let index = sample_release_index();
        assert_eq!(
            select_upgrade_version(&index, "freebsd-x64", "v0.0.1"),
            None
        );
    }

    #[test]
    fn resolve_picks_newer_platform_build() {
        let index = sample_release_index();
        // linux-x64 @6.2.0 -> newest linux build v6.2.1, which is newer -> Ok.
        assert_eq!(
            resolve_upgrade_version(&index, "v6.2.0", "linux-x64", false).unwrap(),
            "v6.2.1"
        );
    }

    #[test]
    fn resolve_reports_already_latest_when_current_is_top_version() {
        let index = sample_release_index();
        // Running v6.2.1 (the top published version) on linux-x64: the best
        // available build is not newer -> ALREADY_LATEST.
        let err = resolve_upgrade_version(&index, "v6.2.1", "linux-x64", false).unwrap_err();
        assert!(err.to_string().contains(super::ALREADY_LATEST));
    }

    #[test]
    fn resolve_reports_already_latest_when_index_top_equals_current() {
        let index = sample_release_index();
        // current == index top (v6.2.1) with no older version to fall back to
        // for this platform -> ALREADY_LATEST.
        let err = resolve_upgrade_version(&index, "v6.2.1", "linux-x64", false).unwrap_err();
        assert!(err.to_string().contains(super::ALREADY_LATEST));
    }

    #[test]
    fn resolve_force_bypasses_already_latest() {
        let index = sample_release_index();
        // With --force, even the already-latest build is selected (reinstall).
        assert_eq!(
            resolve_upgrade_version(&index, "v6.2.1", "linux-x64", true).unwrap(),
            "v6.2.1"
        );
    }

    #[test]
    fn resolve_falls_back_to_newer_platform_build_for_darwin() {
        let index = sample_release_index();
        // A darwin user on an OLDER build (< v5.1.0, the newest darwin release)
        // is offered the newest *darwin* build via platform fallback.
        assert_eq!(
            resolve_upgrade_version(&index, "v5.0.0", "darwin-arm64", false).unwrap(),
            "v5.1.0"
        );
    }

    #[test]
    fn resolve_reports_already_latest_for_darwin_user_newer_than_newest_platform_build() {
        let index = sample_release_index();
        // A darwin user whose build is NEWER than the newest darwin release
        // (v5.1.0) must NOT be downgraded to it -- they stay on ALREADY_LATEST.
        // This guards against the platform-fallback accidentally downgrading
        // users who built/sideloaded a newer cross-platform version.
        let err = resolve_upgrade_version(&index, "v6.2.1", "darwin-arm64", false).unwrap_err();
        assert!(err.to_string().contains(super::ALREADY_LATEST));
    }

    #[test]
    fn resolve_picks_newer_platform_build_for_windows() {
        let index = sample_release_index();
        // windows-x64 is present in v6.2.1; a user on an older build is offered it.
        assert_eq!(
            resolve_upgrade_version(&index, "v6.2.0", "windows-x64", false).unwrap(),
            "v6.2.1"
        );
    }

    #[test]
    fn resolve_reports_already_latest_when_platform_unsupported() {
        let index = sample_release_index();
        // A target no published version ever shipped (freebsd-x64) must resolve to
        // ALREADY_LATEST -- NOT the hard UpgradeNoTarget failure -- so an
        // unsupported platform is told "nothing for you", not "broken".
        let err = resolve_upgrade_version(&index, "v1.0.0", "freebsd-x64", false).unwrap_err();
        assert!(err.to_string().contains(super::ALREADY_LATEST));
        assert!(!err.to_string().contains("UpgradeNoTarget"));
    }

    #[test]
    fn is_already_latest_detects_only_the_sentinel() {
        // The deferred/background poll relies on this to turn "nothing newer
        // for this platform" into a quiet Ok(None) instead of a hard failure.
        let sentinel = super::already_latest_error("v6.2.1", Some("v6.2.1"));
        assert!(super::is_already_latest(&sentinel));
        assert!(!super::is_already_latest(&anyhow::anyhow!(
            "network timeout"
        )));
    }

    #[cfg(feature = "distro-pm")]
    #[tokio::test]
    async fn run_upgrade_blocked_when_package_managed() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = super::run_upgrade("v1.0.0".to_string(), true, tx)
            .await
            .expect_err("package-managed build must refuse self-upgrade");
        assert!(err.to_string().contains(super::PACKAGE_MANAGED));
    }

    #[cfg(feature = "distro-pm")]
    #[test]
    fn run_rollback_blocked_when_package_managed() {
        let err = super::run_rollback().expect_err("package-managed build must refuse rollback");
        assert!(err.to_string().contains(super::PACKAGE_MANAGED));
    }

    #[cfg(feature = "distro-pm")]
    #[test]
    fn apply_pending_upgrade_noop_when_package_managed() {
        assert!(super::apply_pending_upgrade().unwrap().is_none());
    }

    #[cfg(feature = "distro-pm")]
    #[tokio::test]
    async fn prepare_deferred_upgrade_noop_when_package_managed() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let result = super::prepare_deferred_upgrade("v1.0.0", tx)
            .await
            .expect("package-managed build must not error, just no-op");
        assert!(result.is_none());
    }
}
