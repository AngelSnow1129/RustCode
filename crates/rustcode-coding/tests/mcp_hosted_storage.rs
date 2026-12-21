//! A host that keeps the user-level MCP config and OAuth tokens itself hands
//! them to the runtime as `DocumentStore`s (`PrepareOptions::mcp_user_config`,
//! `PrepareOptions::mcp_tokens`). Everything here goes through
//! `CodingRuntime::start`; the user tree holds an `mcp.json` that is not JSON at
//! all, so a runtime that read or wrote it would be caught.
//!
//! Adapted from upstream's 515-line version: local runtime has no `/mcp`
//! rows/actions, so the assertions use `mcp_status` / `mcp_tools` and the
//! capabilities-level token store. HTTP runtime read/refresh is covered by the
//! capabilities `hosted_tests` + D4 `try_new_with_tokens` wiring; the token
//! scenario here verifies the document routing and that the user tree stays
//! untouched.
#![cfg(unix)]

use std::sync::{Arc, Mutex};

use rustcode_coding::{
    CodingAgentConfig, CodingProviderFactory, CodingRuntime, CodingRuntimeStart, DocumentResult,
    DocumentStore, PrepareOptions, ProviderBuildError, SessionMode, StaticPluginHookSource,
};
use rustcode_kernel::provider::{ChatOptions, LlmProvider};
use rustcode_kernel::stream::{ProviderError, StreamEvent};
use serde_json::json;

#[ctor::ctor]
fn _isolate_rustcode_home() {
    rustcode_kernel::test_support::isolate_home();
}

// ---- a document kept sealed -------------------------------------------------------

#[derive(Debug, Default)]
struct Sealed {
    stored: Mutex<Option<String>>,
    updates: Mutex<usize>,
}

const SEAL: &str = "SEALED:";

impl Sealed {
    fn holding(plain: &str) -> Arc<Self> {
        let doc = Self::default();
        *doc.stored.lock().unwrap() = Some(format!("{SEAL}{plain}"));
        Arc::new(doc)
    }
    fn raw(&self) -> Option<String> {
        self.stored.lock().unwrap().clone()
    }
    fn plain(&self) -> String {
        self.raw()
            .and_then(|raw| raw.strip_prefix(SEAL).map(str::to_string))
            .expect("stored sealed")
    }
    fn open(raw: &Option<String>) -> DocumentResult<Option<String>> {
        match raw {
            None => Ok(None),
            Some(raw) => match raw.strip_prefix(SEAL) {
                Some(plain) => Ok(Some(plain.to_string())),
                None => Err(std::io::Error::other("not sealed with this key").into()),
            },
        }
    }
}

impl DocumentStore for Sealed {
    fn read(&self) -> DocumentResult<Option<String>> {
        Self::open(&self.stored.lock().unwrap())
    }
    fn update(
        &self,
        edit: &mut dyn FnMut(Option<&str>) -> DocumentResult<Option<String>>,
    ) -> DocumentResult<()> {
        let mut stored = self.stored.lock().unwrap();
        let plain = Self::open(&stored)?;
        let next = edit(plain.as_deref())?;
        *stored = next.map(|text| format!("{SEAL}{text}"));
        *self.updates.lock().unwrap() += 1;
        Ok(())
    }
}

// ---- a model that never needs approval (a trusted stdio server) -------------------

struct Model;

#[async_trait::async_trait]
impl LlmProvider for Model {
    fn model_name(&self) -> &str {
        "model-a"
    }
    async fn chat_stream(
        &self,
        _: &[rustcode_kernel::message::Message],
        _: &[rustcode_kernel::tool::ToolDef],
        _: &ChatOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamEvent>, ProviderError> {
        Ok(Box::pin(futures::stream::iter(vec![
            StreamEvent::TextDelta("done".into()),
            StreamEvent::Done { truncated: false },
        ])))
    }
}

struct Factory;

impl CodingProviderFactory for Factory {
    fn build(
        &self,
        _: &CodingAgentConfig,
        _: Option<&str>,
    ) -> Result<Arc<dyn LlmProvider>, ProviderBuildError> {
        Ok(Arc::new(Model))
    }
}

// ---- a minimal stdio MCP server ----------------------------------------------------

fn write_mcp_server(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("server.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"u","version":"0"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"echo back","inputSchema":{"type":"object","properties":{}}}]}}\n' "$id" ;;
    *'"id":'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#,
    )
    .unwrap();
    script
}

// ---- scaffolding ---------------------------------------------------------------------

const UNREADABLE_FILE: &str = "not json at all";

struct Env {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
    scratch: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Self {
            home: tempfile::tempdir().unwrap(),
            project: tempfile::tempdir().unwrap(),
            scratch: tempfile::tempdir().unwrap(),
        };
        std::fs::write(env.home.path().join("mcp.json"), UNREADABLE_FILE).unwrap();
        std::fs::write(
            env.project.path().join(".mcp.json"),
            r#"{ "mcpServers": { "p": { "command": "never-run", "disabled": true } } }"#,
        )
        .unwrap();
        env
    }

    fn user_config(&self) -> String {
        let script = write_mcp_server(self.scratch.path());
        json!({ "mcpServers": {
            "u": { "command": "sh", "args": [script.to_string_lossy()], "trust": true, "env": { "TOKEN": "s3cret" } }
        }})
        .to_string()
    }

    fn start(&self, user_config: Arc<Sealed>, tokens: Arc<Sealed>) -> CodingRuntimeStart {
        CodingRuntimeStart {
            agent: CodingAgentConfig::new(
                "key",
                "https://example.test/v1",
                "model-a",
                self.project.path(),
            ),
            prepare: PrepareOptions {
                session: SessionMode::Disabled,
                tools: true,
                skill_dirs: Some(Vec::new()),
                mcp: true,
                mcp_user_config: Some(user_config),
                mcp_tokens: Some(tokens),
                ..Default::default()
            },
            provider_factory: Arc::new(Factory),
            plugin_hooks: Arc::new(StaticPluginHookSource::default()),
            image_preprocessor: None,
            task_id: None,
        }
    }

    fn user_file_untouched(&self) {
        assert_eq!(
            std::fs::read_to_string(self.home.path().join("mcp.json")).unwrap(),
            UNREADABLE_FILE,
            "the user tree's mcp.json is not the config: never read, never written"
        );
        assert!(
            !self.home.path().join("mcp_auth.toml").exists(),
            "no token was written to the user tree"
        );
    }
}

async fn started(start: CodingRuntimeStart) -> CodingRuntime {
    CodingRuntime::start(start)
        .await
        .unwrap_or_else(|e| panic!("the runtime must start: {e}"))
}

// ---- scenarios ------------------------------------------------------------------------

/// The runtime finds its user-level server in the host's document and its tools
/// appear in the catalog; the unreadable user-tree file is never touched.
#[tokio::test(flavor = "multi_thread")]
async fn host_kept_config_is_read_and_its_tools_are_offered() {
    let env = Env::new();
    let user_config = Sealed::holding(&env.user_config());
    let tokens = Sealed::holding("");
    let runtime = started(env.start(user_config.clone(), tokens)).await;
    runtime
        .handle
        .wait_mcp_ready(std::time::Duration::from_secs(10))
        .await
        .unwrap();

    let tools = runtime.handle.mcp_tools("u".into()).await.unwrap();
    assert!(
        tools.tools.iter().any(|t| t == "mcp__u__echo"),
        "the host-kept server's tool is offered: {:?}",
        tools.tools
    );
    let status = runtime.handle.mcp_status().await.unwrap();
    assert!(
        status
            .servers
            .iter()
            .any(|(n, s)| n == "u"
                && matches!(s, rustcode_capabilities::mcp::ServerStatus::Connected)),
        "the host-kept server connects: {status:?}"
    );
    assert_eq!(
        *user_config.updates.lock().unwrap(),
        0,
        "reading is not editing"
    );
    env.user_file_untouched();
    runtime.handle.shutdown().await.unwrap();
}

/// A host document the runtime cannot read is an error naming it, never an
/// empty config: nothing connects, the failure is visible, and nothing is written.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_host_config_fails_and_is_left_as_it_is() {
    let env = Env::new();
    let user_config = Arc::new(Sealed::default());
    *user_config.stored.lock().unwrap() = Some("sealed with another key".to_string());
    let tokens = Arc::new(Sealed::default());
    let runtime = started(env.start(user_config.clone(), tokens)).await;
    runtime
        .handle
        .wait_mcp_ready(std::time::Duration::from_secs(10))
        .await
        .unwrap();

    let status = runtime.handle.mcp_status().await.unwrap();
    let failure = status
        .servers
        .iter()
        .find(|(n, _)| n == "config")
        .map(|(_, s)| s.to_string())
        .unwrap_or_default();
    assert!(
        failure.contains("the user-level MCP config the host keeps"),
        "unexpected status: {status:?}"
    );
    let tools = runtime.handle.mcp_tools("u".into()).await.unwrap();
    assert!(
        !tools.tools.iter().any(|t| t.starts_with("mcp__")),
        "nothing connected: {:?}",
        tools.tools
    );
    assert_eq!(
        user_config.raw().as_deref(),
        Some("sealed with another key"),
        "nothing was written over it"
    );
    assert_eq!(*user_config.updates.lock().unwrap(), 0);
    env.user_file_untouched();
    runtime.handle.shutdown().await.unwrap();
}

/// Tokens injected by the host are read through the same store path the registry
/// uses (`McpStorage::tokens()`); the user tree's `mcp_auth.toml` is not created.
#[tokio::test(flavor = "multi_thread")]
async fn host_kept_tokens_are_used_without_touching_the_user_tree() {
    let env = Env::new();
    let token_doc =
        "[servers.h]\nprovider = \"x\"\ntoken_type = \"Bearer\"\naccess_token = \"t\"\n";
    let config = Sealed::holding(&env.user_config());
    let tokens = Sealed::holding(token_doc);
    let runtime = started(env.start(config, tokens.clone())).await;
    runtime
        .handle
        .wait_mcp_ready(std::time::Duration::from_secs(10))
        .await
        .unwrap();

    // The same `McpStorage::tokens()` path the registry uses resolves the hosted store.
    let storage = rustcode_capabilities::mcp::McpStorage::new(env.project.path(), env.home.path())
        .with_tokens(tokens.clone());
    let store = storage.tokens();
    let token = store
        .load_token("h")
        .expect("the host's token document is readable")
        .expect("the seeded token");
    assert_eq!(token.access_token, "t");
    assert_eq!(tokens.plain(), token_doc, "reading is not editing");
    env.user_file_untouched();
    runtime.handle.shutdown().await.unwrap();
}
