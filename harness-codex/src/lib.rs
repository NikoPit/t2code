//! Codex harness driven by the official `codex app-server` protocol.
//!
//! `codex app-server` is a JSON-RPC service spoken over newline-delimited JSON on stdio. The server
//! still labels that mode experimental, so this backend only relies on the methods and fields the
//! shipped binary documents through `codex app-server generate-json-schema`.

mod activity;
mod approval;
mod connection;
mod elicitation;
mod error;
mod schema;
mod session;
mod threads;
mod transcript;

#[cfg(test)]
mod mock;

pub use connection::ServerConfig;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use async_trait::async_trait;
use t2code_harness::{
    FollowUpSupport, Harness, HarnessCapabilities, HarnessError, HarnessThread, LoadedThread,
    ModelCatalog, ModelSettings, SessionHandle,
};

use connection::ServerHandle;

const DEFAULT_COMMAND: &str = "codex";
const DEFAULT_ARGUMENTS: [&str; 1] = ["app-server"];

/// What this backend can do with a working directory's threads.
///
/// The app server exposes thread listing, archiving, forking and `turn/steer`, so every thread
/// operation is available and a message sent during a turn is injected into that turn.
const CAPABILITIES: HarnessCapabilities = HarnessCapabilities {
    list_threads: true,
    archive_thread: true,
    fork_thread: true,
    follow_up: FollowUpSupport::Steer,
};

/// Codex, driven through its own app server instead of an Agent Client Protocol adapter.
#[derive(Clone)]
pub struct CodexHarness {
    config: ServerConfig,
    #[cfg(test)]
    transport: Option<connection::TransportFactory>,
}

impl Default for CodexHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CodexHarness {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexHarness")
            .field("config", &self.config)
            .finish()
    }
}

impl CodexHarness {
    /// Creates a harness that runs `codex app-server` from `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_command(DEFAULT_COMMAND, DEFAULT_ARGUMENTS)
    }

    /// Creates a harness that runs a specific executable with the given arguments.
    #[must_use]
    pub fn with_command<I, S>(command: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::with_config(ServerConfig::new(command).args(args))
    }

    /// Creates a harness from a fully configured app-server process.
    #[must_use]
    pub fn with_config(config: ServerConfig) -> Self {
        Self {
            config,
            #[cfg(test)]
            transport: None,
        }
    }

    /// Adds an environment variable for the app-server process.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config = self.config.clone().env(key, value);
        self
    }

    /// Returns the process configuration used to start the app server.
    #[must_use]
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    #[cfg(test)]
    fn with_transport(mut self, transport: connection::TransportFactory) -> Self {
        self.transport = Some(transport);
        self
    }

    fn server(&self) -> ServerHandle {
        #[cfg(test)]
        if let Some(transport) = &self.transport {
            return ServerHandle::with_transport(self.config.clone(), transport.clone());
        }
        ServerHandle::new(self.config.clone())
    }

    /// Starts a server, performs the handshake, and runs `operation` against the connection.
    async fn with_connection<T, F, Fut>(&self, operation: F) -> Result<T>
    where
        F: FnOnce(connection::Connection) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let connection = self.server().connect().await?;
        let result = operation(connection.clone()).await;
        connection.kill();
        result
    }
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn is_installed(&self) -> bool {
        self.server().is_installed()
    }

    /// Reports the protocol's fixed capabilities without starting a server.
    async fn capabilities(&self, _working_dir: &Path) -> Result<HarnessCapabilities> {
        Ok(CAPABILITIES)
    }

    /// Lists every thread the server has stored, whichever directory it belongs to.
    ///
    /// The app groups threads by their reported working directory, and filtering here would hide
    /// history from other directories.
    async fn list_threads(&self, _working_dir: &Path) -> Result<Vec<HarnessThread>> {
        let harness_id = self.id();
        self.with_connection(
            |connection| async move { threads::list(&connection, harness_id).await },
        )
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        let cwd = resolve_cwd(working_dir)?;
        self.with_connection(|connection| async move { threads::models(&connection, &cwd).await })
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread> {
        let cwd = resolve_cwd(working_dir)?;
        let settings = settings.clone();
        let default_working_dir = working_dir.to_path_buf();
        let harness_id = self.id();
        self.with_connection(|connection| async move {
            threads::create(
                &connection,
                &cwd,
                &default_working_dir,
                &settings,
                harness_id,
            )
            .await
        })
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn archive_thread(&self, _working_dir: &Path, thread_id: &str) -> Result<()> {
        let thread_id = thread_id.to_owned();
        self.with_connection(
            |connection| async move { threads::archive(&connection, &thread_id).await },
        )
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn load_thread(&self, _working_dir: &Path, thread_id: &str) -> Result<LoadedThread> {
        let thread_id = thread_id.to_owned();
        self.with_connection(
            |connection| async move { threads::load(&connection, &thread_id).await },
        )
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle> {
        if !self.is_installed() {
            return Err(HarnessError::NotInstalled.into());
        }
        let cwd = resolve_cwd(working_dir)?;
        Ok(session::spawn_with(
            self.server(),
            cwd,
            thread_id.to_owned(),
        ))
    }
}

/// Resolves a working directory the same way the app does, so paths match between calls.
fn resolve_cwd(working_dir: &Path) -> Result<PathBuf> {
    if working_dir.is_absolute() {
        return Ok(working_dir.to_path_buf());
    }
    Ok(std::env::current_dir()
        .context("could not determine the current working directory")?
        .join(working_dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use t2code_harness::{
        ActivityStatus, AgentActivityKind, AgentStatus, ApprovalDecision, FileChangeKind,
        FollowUpDelivery, PromptImage, PromptInput, RunEvent, RunOutcome, ThreadMessageContent,
    };

    fn temp_dir() -> std::path::PathBuf {
        tempfile::tempdir().expect("temp dir").keep()
    }

    fn spawn_call<T, F>(future: F) -> tokio::task::JoinHandle<Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        tokio::spawn(future)
    }

    fn prompt(text: &str) -> PromptInput {
        PromptInput {
            prompt: text.to_owned(),
            images: Vec::new(),
            model_settings: ModelSettings::default(),
        }
    }

    #[test]
    fn defaults_to_the_codex_app_server_with_codex_identity() {
        let harness = CodexHarness::default();
        assert_eq!(HARNESS_ID, harness.id());
        assert_eq!("Codex", harness.display_name());
        assert_eq!(
            harness.config().command(),
            Path::new(DEFAULT_COMMAND),
            "the native backend must be the default"
        );
        assert_eq!(harness.config().arguments(), DEFAULT_ARGUMENTS);
    }

    const HARNESS_ID: &str = "codex";

    #[test]
    fn supports_overriding_the_server_command_and_environment() {
        let harness = CodexHarness::with_command("npx", ["-y", "codex", "app-server"])
            .with_env("CODEX_HOME", "/tmp/codex-home");
        assert_eq!(harness.config().command(), Path::new("npx"));
        assert_eq!(harness.config().arguments(), ["-y", "codex", "app-server"]);
        assert_eq!(
            harness
                .config()
                .environment()
                .get("CODEX_HOME")
                .map(String::as_str),
            Some("/tmp/codex-home")
        );
        assert_eq!("codex", harness.id());
    }

    #[test]
    fn reports_installed_only_when_the_command_exists() {
        let dir = temp_dir();
        let missing =
            CodexHarness::with_command(dir.join("missing-codex"), std::iter::empty::<&str>());
        assert!(!missing.is_installed());

        // The `codex` binary is not installed on every machine that runs the tests, so the
        // installed case points at an executable that is guaranteed to exist.
        let existing = std::env::current_exe().expect("test executable path");
        assert!(CodexHarness::with_command(existing, std::iter::empty::<&str>()).is_installed());
    }

    #[tokio::test]
    async fn fails_before_starting_a_missing_server() {
        let dir = temp_dir();
        let harness =
            CodexHarness::with_command(dir.join("missing-codex"), std::iter::empty::<&str>());
        let error = harness
            .open_session(&dir, "thread-1")
            .await
            .err()
            .expect("a missing server cannot open a session");
        assert!(HarnessError::is_not_installed(&error));

        let error = harness
            .list_threads(&dir)
            .await
            .expect_err("a missing server cannot list threads");
        assert!(HarnessError::is_not_installed(&error));
    }

    #[tokio::test]
    async fn describes_full_thread_support_without_starting_a_server() {
        let harness = CodexHarness::with_command("/nonexistent/codex", std::iter::empty::<&str>());
        assert_eq!(
            harness.capabilities(Path::new(".")).await.unwrap(),
            CAPABILITIES
        );
        assert_eq!(
            CAPABILITIES,
            HarnessCapabilities {
                list_threads: true,
                archive_thread: true,
                fork_thread: true,
                follow_up: FollowUpSupport::Steer,
            }
        );
    }

    #[tokio::test]
    async fn lists_threads_across_pages_and_every_user_facing_source_kind() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            async move { harness.list_threads(&dir).await }
        });

        server.serve_initialize().await;
        let params = server
            .reply(
                "thread/list",
                json!({
                    "data": [{
                        "id": "thread-1",
                        "preview": "First prompt",
                        "name": "Fix the flaky test",
                        "cwd": "/tmp/project",
                        "updatedAt": 1_797_405_061_i64,
                        "model": "gpt-6.3-astra",
                        "reasoningEffort": "low",
                    }],
                    "nextCursor": "page-2",
                }),
            )
            .await;
        assert_eq!(
            params["sourceKinds"],
            json!(["cli", "exec", "appServer", "vscode", "unknown"]),
            "thread/list hides CLI and exec threads unless the client asks for them"
        );
        assert_eq!(params["cursor"], Value::Null);
        assert!(
            params.get("cwd").is_none(),
            "listing must not filter to a single directory"
        );

        let params = server
            .reply(
                "thread/list",
                json!({
                    "data": [{
                        "id": "thread-2",
                        "preview": "",
                        "name": null,
                        "cwd": "/tmp/project",
                        "updatedAt": 1_797_405_062_i64,
                    }],
                    "nextCursor": null,
                }),
            )
            .await;
        assert_eq!(params["cursor"], json!("page-2"));

        let threads = call.await.expect("task").expect("threads");
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].id, "thread-1");
        assert_eq!(threads[0].harness_id, "codex");
        assert_eq!(threads[0].name.as_deref(), Some("Fix the flaky test"));
        assert_eq!(threads[0].title(), "Fix the flaky test");
        assert_eq!(threads[0].preview, "First prompt");
        assert_eq!(
            threads[0].working_dir.as_deref(),
            Some(Path::new("/tmp/project"))
        );
        assert_eq!(threads[0].model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(threads[0].reasoning_effort.as_deref(), Some("low"));
        assert!(threads[0].updated_at.is_some());
        assert_eq!(threads[1].title(), t2code_harness::UNTITLED_THREAD_TITLE);
        assert_eq!(threads[1].model, None);
    }

    #[tokio::test]
    async fn rejects_a_repeated_thread_list_cursor() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            async move { harness.list_threads(&dir).await }
        });

        server.serve_initialize().await;
        server
            .reply(
                "thread/list",
                json!({"data": [], "nextCursor": "same-cursor"}),
            )
            .await;
        server
            .reply(
                "thread/list",
                json!({"data": [], "nextCursor": "same-cursor"}),
            )
            .await;
        let error = call
            .await
            .expect("task")
            .expect_err("a repeated cursor is an error");
        assert!(error.to_string().contains("repeated thread-list cursor"));
    }

    #[tokio::test]
    async fn maps_the_model_catalog_and_the_configured_defaults() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            async move { harness.list_models(&dir).await }
        });

        server.serve_initialize().await;
        server
            .reply(
                "model/list",
                json!({
                    "data": [
                        {
                            "id": "gpt-6.3-astra",
                            "displayName": "GPT-6.3-Astra",
                            "supportedReasoningEfforts": [
                                {"reasoningEffort": "low", "description": "Fast"},
                                {"reasoningEffort": "high", "description": "Thorough"},
                            ],
                            "defaultReasoningEffort": "low",
                            "isDefault": true,
                        },
                        {
                            "id": "gpt-5.1-codex-mini",
                            "displayName": "GPT-5.1-Codex-Mini",
                            "supportedReasoningEfforts": [
                                {"reasoningEffort": "low", "description": "Fast"},
                            ],
                            "defaultReasoningEffort": "low",
                            "isDefault": false,
                        },
                    ],
                    "nextCursor": null,
                }),
            )
            .await;
        let params = server
            .reply(
                "config/read",
                json!({
                    "config": {
                        "model": "gpt-5.1-codex-mini",
                        "model_reasoning_effort": "low",
                    },
                }),
            )
            .await;
        assert_eq!(params["cwd"], json!(dir.to_string_lossy()));

        let catalog = call.await.expect("task").expect("catalog");
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].display_name, "GPT-6.3-Astra");
        assert_eq!(catalog.models[0].reasoning_efforts.len(), 2);
        assert_eq!(
            catalog.default_settings,
            ModelSettings {
                model: Some("gpt-5.1-codex-mini".to_owned()),
                reasoning_effort: Some("low".to_owned()),
            }
        );
    }

    #[tokio::test]
    async fn creates_a_thread_with_the_requested_model_and_effort() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            let settings = ModelSettings {
                model: Some("gpt-5.1-codex-mini".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            };
            async move { harness.create_thread(&dir, &settings).await }
        });

        server.serve_initialize().await;
        let params = server
            .reply(
                "thread/start",
                json!({
                    "thread": {"id": "thread-9", "preview": "", "cwd": "/tmp/project"},
                    "model": "gpt-5.1-codex-mini",
                    "reasoningEffort": "low",
                }),
            )
            .await;
        assert_eq!(params["cwd"], json!(dir.to_string_lossy()));
        assert_eq!(params["model"], json!("gpt-5.1-codex-mini"));

        let params = server.reply("thread/settings/update", json!({})).await;
        assert_eq!(params["threadId"], json!("thread-9"));
        assert_eq!(params["effort"], json!("high"));

        let params = server
            .reply("thread/unsubscribe", json!({"status": "notLoaded"}))
            .await;
        assert_eq!(
            params["threadId"],
            json!("thread-9"),
            "the creating connection must release the writer"
        );

        let thread = call.await.expect("task").expect("thread");
        assert_eq!(thread.id, "thread-9");
        assert_eq!(thread.harness_id, "codex");
        assert_eq!(thread.working_dir.as_deref(), Some(dir.as_path()));
        assert_eq!(thread.model.as_deref(), Some("gpt-5.1-codex-mini"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(thread.name, None);
        assert_eq!(thread.preview, "");
    }

    #[tokio::test]
    async fn keeps_the_server_effort_when_it_rejects_the_requested_one() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            let settings = ModelSettings {
                model: None,
                reasoning_effort: Some("unsupported".to_owned()),
            };
            async move { harness.create_thread(&dir, &settings).await }
        });

        server.serve_initialize().await;
        server
            .reply(
                "thread/start",
                json!({
                    "thread": {"id": "thread-4", "preview": "", "cwd": "/tmp/project"},
                    "model": "gpt-6.3-astra",
                    "reasoningEffort": "xhigh",
                }),
            )
            .await;
        server
            .fail("thread/settings/update", -32602, "unknown reasoning effort")
            .await;
        server
            .reply("thread/unsubscribe", json!({"status": "notLoaded"}))
            .await;

        let thread = call.await.expect("task").expect("thread");
        assert_eq!(thread.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("xhigh"));
    }

    #[tokio::test]
    async fn archiving_a_thread_the_server_forgot_succeeds() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            async move { harness.archive_thread(&dir, "gone").await }
        });
        server.serve_initialize().await;
        server
            .fail(
                "thread/archive",
                -32600,
                "no rollout found for thread id gone",
            )
            .await;
        call.await.expect("task").expect("archiving is idempotent");
    }

    #[tokio::test]
    async fn reports_other_archive_failures() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            async move { harness.archive_thread(&dir, "thread-1").await }
        });
        server.serve_initialize().await;
        server
            .fail("thread/archive", -32600, "disk is read-only")
            .await;
        let error = call.await.expect("task").expect_err("failure");
        assert!(error.to_string().contains("disk is read-only"));
    }

    #[tokio::test]
    async fn loads_history_from_the_paginated_turn_and_item_lists() {
        let (harness, mut server) = mock::harness();
        let dir = temp_dir();
        let call = spawn_call({
            let harness = harness.clone();
            let dir = dir.clone();
            async move { harness.load_thread(&dir, "thread-1").await }
        });

        server.serve_initialize().await;
        let params = server
            .reply(
                "thread/read",
                json!({
                    "thread": {
                        "id": "thread-1",
                        "preview": "hi",
                        "name": "Named thread",
                        "cwd": "/tmp/project",
                    },
                }),
            )
            .await;
        assert_eq!(params["includeTurns"], json!(false));

        // The newest turn first, with a summary view so its items need a second request.
        let params = server
            .reply(
                "thread/turns/list",
                json!({
                    "data": [{
                        "id": "turn-2",
                        "itemsView": "summary",
                        "status": "completed",
                        "items": [],
                    }],
                    "nextCursor": null,
                }),
            )
            .await;
        assert_eq!(params["itemsView"], json!("full"));

        server
            .reply(
                "thread/items/list",
                json!({
                    "data": [
                        {"item": {
                            "type": "userMessage",
                            "id": "user-2",
                            "content": [{"type": "text", "text": "second", "text_elements": []}],
                        }},
                        {"item": {"type": "agentMessage", "id": "msg-2", "text": "reply"}},
                        {"item": {
                            "type": "fileChange",
                            "id": "exec-2",
                            "status": "completed",
                            "changes": [{
                                "path": "note.txt",
                                "kind": {"type": "update", "move_path": null},
                                "diff": "@@ -1 +1 @@\n-a\n+b\n",
                            }],
                        }},
                    ],
                    "nextCursor": null,
                }),
            )
            .await;

        let loaded = call.await.expect("task").expect("history");
        assert_eq!(loaded.title.as_deref(), Some("Named thread"));
        assert!(loaded.context_usage.is_none());
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(
            loaded.messages[0].content,
            ThreadMessageContent::User {
                text: "second".to_owned(),
                images: Vec::new(),
            }
        );
        assert_eq!(
            loaded.messages[1].content,
            ThreadMessageContent::Assistant {
                text: "reply".to_owned(),
            }
        );
        assert!(matches!(
            &loaded.messages[2].content,
            ThreadMessageContent::Activity(activity)
                if activity.status == Some(ActivityStatus::Completed)
                    && matches!(
                        &activity.kind,
                        AgentActivityKind::FileChange { change }
                            if change.kind == FileChangeKind::Modified && change.diff == "-a\n+b"
                    )
        ));
    }

    #[tokio::test]
    async fn a_session_reports_turn_events_until_the_turn_completes() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let handle = session::spawn_with(server, dir.clone(), "thread-1".to_owned());

        mock.serve_initialize().await;
        let params = mock
            .reply(
                "thread/resume",
                json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
            )
            .await;
        assert_eq!(params["threadId"], json!("thread-1"));
        assert_eq!(params["excludeTurns"], json!(true));

        let mut handle = handle;
        handle.send_prompt(prompt("run the tests")).await.unwrap();
        let params = mock
            .reply(
                "turn/start",
                json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
            )
            .await;
        assert_eq!(params["threadId"], json!("thread-1"));
        assert_eq!(params["input"][0]["type"], json!("text"));
        assert_eq!(params["input"][0]["text"], json!("run the tests"));
        assert_eq!(params["input"][0]["text_elements"], json!([]));

        mock.notify(
            "turn/started",
            json!({"threadId": "thread-1", "turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "item/started",
            json!({
                "item": {
                    "type": "commandExecution",
                    "id": "exec-1",
                    "command": "/bin/zsh -lc 'cargo test'",
                    "status": "inProgress",
                },
                "threadId": "thread-1",
                "turnId": "turn-1",
            }),
        )
        .await;
        mock.notify(
            "item/commandExecution/outputDelta",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "exec-1",
                "delta": "running 1 test\n",
            }),
        )
        .await;
        mock.notify(
            "item/completed",
            json!({
                "item": {
                    "type": "commandExecution",
                    "id": "exec-1",
                    "command": "/bin/zsh -lc 'cargo test'",
                    "status": "completed",
                    "aggregatedOutput": "running 1 test\n",
                    "exitCode": 0,
                },
                "threadId": "thread-1",
                "turnId": "turn-1",
            }),
        )
        .await;
        mock.notify(
            "item/agentMessage/delta",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "msg-1",
                "delta": "All green",
            }),
        )
        .await;
        mock.notify(
            "thread/tokenUsage/updated",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "tokenUsage": {
                    "total": {"totalTokens": 10_902},
                    "modelContextWindow": 258_400,
                },
            }),
        )
        .await;
        mock.notify(
            "turn/completed",
            json!({
                "threadId": "thread-1",
                "turn": {"id": "turn-1", "status": "completed"},
            }),
        )
        .await;

        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            let finished = matches!(event, RunEvent::Finished(_));
            events.push(event);
            if finished {
                break;
            }
        }

        assert!(matches!(events[0], RunEvent::Status(AgentStatus::Starting)));
        assert!(matches!(events[1], RunEvent::Status(AgentStatus::Working)));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::Activity { item_id, activity }
                if item_id.as_str() == "exec-1"
                    && activity.status == Some(ActivityStatus::Running)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::Activity { activity, .. }
                if matches!(
                    &activity.kind,
                    AgentActivityKind::CommandExecution { output: Some(output), .. }
                        if output == "running 1 test\n"
                )
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::AssistantTextDelta { item_id, delta }
                if item_id.as_str() == "msg-1" && delta == "All green"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::ContextUsageUpdate(usage)
                if usage.used == 10_902 && usage.size == 258_400 && usage.cost.is_none()
        )));
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished(RunOutcome::Succeeded))
        ));
    }

    #[tokio::test]
    async fn a_second_client_on_the_same_thread_reports_the_thread_as_in_use() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.fail(
            "thread/resume",
            -32600,
            "thread thread-1 already has an active writer",
        )
        .await;

        let mut handle = handle;
        let event = handle.next_event().await.expect("an outcome");
        assert!(matches!(
            event,
            RunEvent::Finished(RunOutcome::Failed(HarnessError::ThreadInUse))
        ));
    }

    #[tokio::test]
    async fn a_thread_the_server_forgot_is_started_again_under_a_new_id() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let handle = session::spawn_with(server, dir, "stale-thread".to_owned());

        mock.serve_initialize().await;
        mock.fail(
            "thread/resume",
            -32600,
            "no rollout found for thread id stale-thread",
        )
        .await;
        mock.reply(
            "thread/start",
            json!({"thread": {"id": "fresh-thread", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;

        let mut handle = handle;
        assert!(matches!(
            handle.next_event().await,
            Some(RunEvent::ThreadIdChanged(id)) if id == "fresh-thread"
        ));
    }

    #[tokio::test]
    async fn answers_a_command_approval_with_a_binary_decision() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let handle = session::spawn_with(server, dir, "thread-1".to_owned());
        let mut handle = handle;

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle
            .send_prompt(prompt("delete the build directory"))
            .await
            .unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;

        let approval = mock
            .send_request(
                "item/commandExecution/requestApproval",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "exec-1",
                    "startedAtMs": 1,
                    "kind": "command",
                    "command": "/bin/zsh -lc 'rm -rf build'",
                    "reason": "needs write access",
                }),
            )
            .await;

        let mut approval_request = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::ApprovalRequired(request) = event {
                approval_request = Some(request);
                break;
            }
        }
        let request = approval_request.expect("an approval request");
        assert_eq!(request.description, "$ rm -rf build\n\nneeds write access");
        assert_eq!(request.id, approval.to_string());

        handle
            .respond(request.id.clone(), ApprovalDecision::Allow)
            .await
            .unwrap();
        assert_eq!(
            mock.await_response(&approval).await,
            json!({"decision": "accept"})
        );
        assert!(matches!(
            handle.next_event().await,
            Some(RunEvent::ApprovalResolved { .. })
        ));
    }

    #[tokio::test]
    async fn answers_a_file_change_approval_with_the_paths_it_lists() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("edit the note")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "item/started",
            json!({
                "item": {
                    "type": "fileChange",
                    "id": "exec-2",
                    "status": "inProgress",
                    "changes": [{
                        "path": "note.txt",
                        "kind": {"type": "update", "move_path": null},
                        "diff": "",
                    }],
                },
                "threadId": "thread-1",
                "turnId": "turn-1",
            }),
        )
        .await;

        let approval = mock
            .send_request(
                "item/fileChange/requestApproval",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "exec-2",
                    "startedAtMs": 2,
                }),
            )
            .await;

        let mut description = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::ApprovalRequired(request) = event {
                description = Some(request.description);
                handle
                    .respond(request.id, ApprovalDecision::Deny)
                    .await
                    .unwrap();
                break;
            }
        }
        assert_eq!(
            description.as_deref(),
            Some("Apply file changes\n\nnote.txt")
        );
        assert_eq!(
            mock.await_response(&approval).await,
            json!({"decision": "decline"})
        );
    }

    #[tokio::test]
    async fn steers_a_running_turn_and_reports_the_acceptance() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("count to ten")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "turn/started",
            json!({"threadId": "thread-1", "turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;

        handle
            .follow_up(
                "follow-1".to_owned(),
                "Actually stop".to_owned(),
                Vec::new(),
                FollowUpDelivery::Steer,
            )
            .unwrap();
        let params = mock.reply("turn/steer", json!({"turnId": "turn-1"})).await;
        assert_eq!(params["expectedTurnId"], json!("turn-1"));
        assert_eq!(params["input"][0]["text"], json!("Actually stop"));

        let mut accepted = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::FollowUpAccepted { id, text, delivery } = event {
                accepted = Some((id, text, delivery));
                break;
            }
        }
        assert_eq!(
            accepted,
            Some((
                "follow-1".to_owned(),
                "Actually stop".to_owned(),
                FollowUpDelivery::Steer
            ))
        );
    }

    #[tokio::test]
    async fn rejects_a_queued_follow_up_because_codex_only_steers() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("count to ten")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;

        handle
            .follow_up(
                "follow-2".to_owned(),
                "queued".to_owned(),
                Vec::new(),
                FollowUpDelivery::Queue,
            )
            .unwrap();

        let mut rejected = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::FollowUpRejected { id, error } = event {
                rejected = Some((id, error));
                break;
            }
        }
        let (id, error) = rejected.expect("a rejection");
        assert_eq!(id, "follow-2");
        assert_eq!(
            error,
            HarnessError::Other("Codex cannot queue follow-up messages".to_owned())
        );
    }

    #[tokio::test]
    async fn a_prompt_sent_during_a_turn_reports_the_thread_as_busy() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("count to ten")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "turn/started",
            json!({"threadId": "thread-1", "turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;

        let error = handle
            .send_prompt(prompt("and again"))
            .await
            .expect_err("a second prompt cannot start");
        assert_eq!(
            error.downcast_ref::<HarnessError>(),
            Some(&HarnessError::ThreadBusy)
        );
    }

    #[tokio::test]
    async fn interrupts_the_running_turn_when_the_app_cancels() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("count to ten")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "turn/started",
            json!({"threadId": "thread-1", "turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;

        assert!(handle.cancel_turn());
        let params = mock.reply("turn/interrupt", json!({})).await;
        assert_eq!(params["turnId"], json!("turn-1"));

        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            let finished = matches!(event, RunEvent::Finished(_));
            events.push(event);
            if finished {
                break;
            }
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RunEvent::Status(AgentStatus::Cancelling)))
        );
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished(RunOutcome::Cancelled))
        ));
    }

    #[tokio::test]
    async fn maps_an_elicitation_request_and_answers_it() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle
            .send_prompt(prompt("ask me something"))
            .await
            .unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;

        let request = mock
            .send_request(
                "item/tool/requestUserInput",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "itemId": "item-1",
                    "isBlocking": true,
                    "questions": [{
                        "id": "approach",
                        "header": "Approach",
                        "question": "Which approach?",
                        "isOther": true,
                        "isSecret": false,
                        "options": [
                            {"label": "Fast", "description": "Ship now"},
                            {"label": "Safe", "description": ""},
                        ],
                    }],
                }),
            )
            .await;

        let mut elicitation_request = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::ElicitationRequired(request) = event {
                elicitation_request = Some(request);
                break;
            }
        }
        let elicitation = elicitation_request.expect("an elicitation");
        assert_eq!(elicitation.message, "Which approach?");
        assert!(elicitation.blocks_turn);
        let t2code_harness::ElicitationMode::Form(form) = &elicitation.mode else {
            panic!("expected a form");
        };
        assert_eq!(form.fields.len(), 1);
        assert_eq!(form.fields[0].name, "approach");

        let mut answers = std::collections::BTreeMap::new();
        answers.insert(
            "approach".to_owned(),
            t2code_harness::ElicitationValue::String("Fast".to_owned()),
        );
        handle
            .respond_elicitation(
                elicitation.id,
                t2code_harness::ElicitationAction::Accept(answers),
            )
            .await
            .unwrap();
        assert_eq!(
            mock.await_response(&request).await,
            json!({"answers": {"approach": {"answers": ["Fast"]}}}),
        );
    }

    #[tokio::test]
    async fn send_prompt_forwards_images_as_data_urls() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle
            .send_prompt(PromptInput {
                prompt: "what is this?".to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: b"image".to_vec().into(),
                }],
                model_settings: ModelSettings {
                    model: Some("gpt-6.3-astra".to_owned()),
                    reasoning_effort: Some("high".to_owned()),
                },
            })
            .await
            .unwrap();
        let params = mock
            .reply(
                "turn/start",
                json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
            )
            .await;
        assert_eq!(params["input"][0]["text"], json!("what is this?"));
        assert_eq!(
            params["input"][1],
            json!({"type": "image", "url": "data:image/png;base64,aW1hZ2U="})
        );
        assert_eq!(params["model"], json!("gpt-6.3-astra"));
        assert_eq!(params["effort"], json!("high"));
    }

    #[tokio::test]
    async fn a_failed_turn_reports_the_server_error() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("count to ten")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "turn/completed",
            json!({
                "threadId": "thread-1",
                "turn": {
                    "id": "turn-1",
                    "status": "failed",
                    "error": {"message": "the model refused"},
                },
            }),
        )
        .await;

        let mut outcome = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::Finished(finished) = event {
                outcome = Some(finished);
                break;
            }
        }
        assert_eq!(
            outcome,
            Some(RunOutcome::Failed(HarnessError::Other(
                "the model refused".to_owned()
            )))
        );
    }

    #[tokio::test]
    async fn an_interrupted_turn_reports_cancelled() {
        let (server, mut mock) = mock::session();
        let dir = temp_dir();
        let mut handle = session::spawn_with(server, dir, "thread-1".to_owned());

        mock.serve_initialize().await;
        mock.reply(
            "thread/resume",
            json!({"thread": {"id": "thread-1", "preview": "", "cwd": "/tmp/project"}}),
        )
        .await;
        handle.send_prompt(prompt("count to ten")).await.unwrap();
        mock.reply(
            "turn/start",
            json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        )
        .await;
        mock.notify(
            "turn/completed",
            json!({
                "threadId": "thread-1",
                "turn": {"id": "turn-1", "status": "interrupted"},
            }),
        )
        .await;

        let mut outcome = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::Finished(finished) = event {
                outcome = Some(finished);
                break;
            }
        }
        assert_eq!(outcome, Some(RunOutcome::Cancelled));
    }

    // The tests below need the real `codex` binary and a logged-in account.

    #[tokio::test]
    #[ignore = "requires the codex binary and a logged-in account"]
    async fn live_lists_threads_and_models() {
        let harness = CodexHarness::default();
        assert!(harness.is_installed());

        let dir = std::env::current_dir().unwrap();
        let models = harness.list_models(&dir).await.expect("model catalog");
        assert!(!models.models.is_empty(), "expected at least one model");
        eprintln!(
            "models: {:?} default: {:?}",
            models
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            models.default_settings
        );

        let threads = harness.list_threads(&dir).await.expect("threads");
        eprintln!("threads: {}", threads.len());
        for thread in threads.iter().take(5) {
            eprintln!(
                "  {} name={:?} model={:?} effort={:?} cwd={:?}",
                thread.id, thread.name, thread.model, thread.reasoning_effort, thread.working_dir
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires the codex binary and a logged-in account"]
    async fn live_runs_a_turn_with_a_command_and_archives_it() {
        let harness = CodexHarness::default();
        assert!(harness.is_installed());
        let dir = std::env::current_dir().unwrap();

        let thread = harness
            .create_thread(&dir, &ModelSettings::default())
            .await
            .expect("thread");
        eprintln!(
            "created {} model={:?} effort={:?}",
            thread.id, thread.model, thread.reasoning_effort
        );

        let mut handle = harness
            .open_session(&dir, &thread.id)
            .await
            .expect("session");
        // A thread with no stored rollout cannot be resumed, so the session reports the id it
        // really runs on.
        let mut active_id = thread.id.clone();
        handle
            .send_prompt(PromptInput {
                prompt: "Run the shell command `echo hello-from-t2code` and then reply DONE."
                    .to_owned(),
                images: Vec::new(),
                model_settings: ModelSettings::default(),
            })
            .await
            .expect("prompt");

        let mut saw_command = None;
        let mut outcome = None;
        while let Some(event) = handle.next_event().await {
            match event {
                RunEvent::ThreadIdChanged(thread_id) => active_id = thread_id,
                RunEvent::Activity { activity, .. } => {
                    if let AgentActivityKind::CommandExecution {
                        command,
                        output,
                        exit_code,
                        ..
                    } = &activity.kind
                    {
                        saw_command = Some((command.clone(), output.clone(), *exit_code));
                    }
                }
                RunEvent::ApprovalRequired(request) => {
                    eprintln!("  approving: {}", request.description);
                    handle
                        .respond(request.id, ApprovalDecision::Allow)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(finished) => {
                    outcome = Some(finished);
                    break;
                }
                other => eprintln!("  event: {other:?}"),
            }
        }
        handle.close().await;

        eprintln!("command: {saw_command:?} outcome: {outcome:?}");
        assert_eq!(outcome, Some(RunOutcome::Succeeded));
        let (command, output, exit_code) = saw_command.expect("a command activity");
        assert!(command.contains("echo hello-from-t2code"), "{command}");

        eprintln!("active thread: {active_id}");
        let loaded = harness
            .load_thread(&dir, &active_id)
            .await
            .expect("history");
        eprintln!("history messages: {}", loaded.messages.len());
        assert!(!loaded.messages.is_empty());
        assert!(loaded.title.is_some() || loaded.messages.len() > 1);

        let forked = harness
            .open_session(&dir, &active_id)
            .await
            .expect("session for fork");
        let forked_id = forked.fork().await.expect("fork");
        forked.close().await;
        eprintln!("forked into {forked_id}");
        assert_ne!(forked_id, active_id);

        harness
            .archive_thread(&dir, &active_id)
            .await
            .expect("archive");
        harness
            .archive_thread(&dir, &forked_id)
            .await
            .expect("archive fork");
        eprintln!("output: {output:?} exit_code: {exit_code:?}");
    }
}
