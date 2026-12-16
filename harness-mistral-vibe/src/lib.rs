//! Mistral Vibe harness, driving Vibe's own app server (`vibe-app-server`).
//!
//! The app server is a JSON-RPC 2.0 peer over newline-delimited stdio with a protocol version
//! handshake, session lifecycle calls (`session/list`, `session/resume`, `session/start`,
//! `session/fork`, `session/archive`), turn calls (`turn/start`, `turn/steer`,
//! `session/turn/enqueue`, `turn/interrupt`), a replayable event stream (`history/entryAdded`,
//! `history/entryUpdated`, `session/updated`, `session/statsUpdated`, `turn/started`,
//! `turn/completed`), and `callback/call` requests for approvals and questions.
//!
//! Thread operations are short-lived: each trait call starts a child, does its work and lets the
//! child exit. `open_session` keeps one child for the life of the [`SessionHandle`].

mod patch;
mod protocol;
mod rpc;
mod session;
mod translate;
mod uuid;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::json;
use t2code_harness::{
    FollowUpSupport, Harness, HarnessCapabilities, HarnessId, HarnessModel, HarnessThread,
    LoadedThread, ModelCatalog, ModelSettings, ReasoningEffort, SessionHandle,
};

use crate::{
    protocol::{AttachResponse, ConfigReadResponse, ConfigView, SessionListResponse},
    rpc::Connection,
    session::SessionConfig,
};

/// The executable the harness drives by default.
pub const DEFAULT_COMMAND: &str = "vibe-app-server";

/// Mistral Vibe, driven through its own app server.
#[derive(Clone, Debug)]
pub struct MistralVibeHarness {
    command: PathBuf,
    args: Vec<String>,
}

impl Default for MistralVibeHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl MistralVibeHarness {
    /// Creates a harness driving `vibe-app-server` from `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_command(DEFAULT_COMMAND, std::iter::empty::<&str>())
    }

    /// Creates a harness driving a custom app-server executable and arguments.
    #[must_use]
    pub fn with_command<I, S>(command: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// The app-server executable this harness starts.
    #[must_use]
    pub fn command(&self) -> &Path {
        &self.command
    }

    /// The arguments this harness passes to the app server.
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        &self.args
    }

    /// Starts an app server for one short-lived call and performs the handshake.
    async fn connect(&self, cwd: &Path) -> Result<Connection> {
        let (connection, _inbound) =
            Connection::spawn_with_inbound(&self.command, &self.args, cwd)?;
        connection.initialize(cwd).await?;
        Ok(connection)
    }

    async fn read_config(&self, connection: &Connection, cwd: &Path) -> Result<ConfigView> {
        let value = connection
            .request(
                "config/read",
                json!({ "cwd": server_cwd(cwd).to_string_lossy() }),
            )
            .await?;
        let response: ConfigReadResponse =
            serde_json::from_value(value).context("could not read the Vibe configuration")?;
        Ok(response.config)
    }

    /// Maps a listed session to a thread, spelling its folder the way the caller did.
    ///
    /// The app server reports a session's folder resolved, so a working directory reached
    /// through a link would otherwise come back as a different folder than the one t2code
    /// created the thread with.
    fn thread_from(
        &self,
        item: protocol::ListedSession,
        working_dir: &Path,
        resolved_working_dir: &Path,
    ) -> HarnessThread {
        let working_dir = item
            .cwd
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from)
            .map(|cwd| {
                if cwd == resolved_working_dir {
                    working_dir.to_path_buf()
                } else {
                    cwd
                }
            });
        HarnessThread {
            id: item.id,
            harness_id: HarnessId::from(self.id()),
            updated_at: session::system_time(item.updated_at),
            name: item
                .title
                .map(|title| title.trim().to_owned())
                .filter(|title| !title.is_empty()),
            preview: item.preview,
            working_dir,
            model: optional(item.model),
            reasoning_effort: optional(item.reasoning_effort),
        }
    }
}

fn optional(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Makes a relative working directory absolute, as the app server needs an absolute `cwd`.
fn resolve_cwd(working_dir: &Path) -> Result<PathBuf> {
    if working_dir.is_absolute() {
        return Ok(working_dir.to_path_buf());
    }
    Ok(std::env::current_dir()
        .context("could not determine the current working directory")?
        .join(working_dir))
}

/// The folder as the app server will report it, so a session filters to the same spelling even
/// when the working directory is reached through a link.
fn server_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn catalog_from(config: &ConfigView) -> ModelCatalog {
    let default_model = optional(Some(
        config
            .active_model
            .as_ref()
            .map(|model| model.alias.clone())
            .unwrap_or_else(|| config.default_model_alias.clone()),
    ));
    let default_effort = optional(Some(
        config
            .active_model
            .as_ref()
            .map(|model| model.thinking.clone())
            .unwrap_or_default(),
    ));

    let models = config
        .models
        .iter()
        .map(|model| {
            let id = model.alias.clone();
            HarnessModel {
                display_name: optional(Some(model.display_name.clone()))
                    .unwrap_or_else(|| id.clone()),
                id,
                reasoning_efforts: model
                    .thinking_levels
                    .iter()
                    .map(|level| ReasoningEffort {
                        effort: level.clone(),
                        description: String::new(),
                    })
                    .collect(),
                default_reasoning_effort: optional(Some(model.thinking.clone())),
            }
        })
        .collect::<Vec<_>>();

    ModelCatalog {
        models,
        default_settings: ModelSettings {
            model: default_model,
            reasoning_effort: default_effort,
        },
    }
}

#[async_trait]
impl Harness for MistralVibeHarness {
    fn id(&self) -> &'static str {
        "mistral-vibe"
    }

    fn display_name(&self) -> &'static str {
        "Mistral Vibe"
    }

    fn is_installed(&self) -> bool {
        which::which(&self.command).is_ok()
    }

    /// Every thread operation is native to the app server, and a message sent while a turn runs
    /// can either be injected into it (`turn/steer`) or queued behind it
    /// (`session/turn/enqueue`).
    async fn capabilities(&self, _working_dir: &Path) -> Result<HarnessCapabilities> {
        Ok(HarnessCapabilities {
            list_threads: true,
            archive_thread: true,
            fork_thread: true,
            follow_up: FollowUpSupport::Steer,
        })
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
        let cwd = resolve_cwd(working_dir)?;
        let connection = self.connect(&cwd).await?;
        let resolved = server_cwd(&cwd);
        let folder = resolved.to_string_lossy().into_owned();

        let mut threads = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let mut params = json!({ "cwd": folder, "limit": 200 });
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let value = connection.request("session/list", params).await?;
            let page: SessionListResponse =
                serde_json::from_value(value).context("could not read the Vibe session list")?;
            threads.extend(
                page.items
                    .into_iter()
                    .map(|item| self.thread_from(item, &cwd, &resolved)),
            );

            match page.next_cursor {
                Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                Some(_) => bail!(
                    "{} returned a repeated session-list cursor",
                    self.display_name()
                ),
                None => break,
            }
        }
        Ok(threads)
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        let cwd = resolve_cwd(working_dir)?;
        let connection = self.connect(&cwd).await?;
        let config = self.read_config(&connection, &cwd).await?;
        Ok(catalog_from(&config))
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread> {
        let cwd = resolve_cwd(working_dir)?;
        // Reading the config proves the app server answers before the thread is handed out, and
        // supplies the model a thread started without settings will run.
        let connection = self.connect(&cwd).await?;
        let catalog = catalog_from(&self.read_config(&connection, &cwd).await?);

        Ok(HarnessThread {
            id: uuid::v4(),
            harness_id: HarnessId::from(self.id()),
            updated_at: Some(SystemTime::now()),
            name: None,
            preview: String::new(),
            working_dir: Some(cwd),
            model: optional(settings.model.clone()).or(catalog.default_settings.model),
            reasoning_effort: optional(settings.reasoning_effort.clone())
                .or(catalog.default_settings.reasoning_effort),
        })
    }

    async fn archive_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()> {
        let cwd = resolve_cwd(working_dir)?;
        let connection = self.connect(&cwd).await?;
        match connection
            .request(
                "session/archive",
                json!({ "sessionId": thread_id, "archived": true }),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if rpc::RpcError::is_not_found(&error) => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("could not archive session {thread_id}"))
            }
        }
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<LoadedThread> {
        let cwd = resolve_cwd(working_dir)?;
        let connection = self.connect(&cwd).await?;
        let value = match connection
            .request(
                "session/read",
                json!({
                    "sessionId": thread_id,
                    "history": { "limit": 500 },
                    "turns": { "limit": 1 },
                }),
            )
            .await
        {
            Ok(value) => value,
            // A thread created here is only stored once it has run a turn.
            Err(error) if rpc::RpcError::is_not_found(&error) => return Ok(LoadedThread::default()),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read session {thread_id}"));
            }
        };
        let response: AttachResponse = serde_json::from_value(value)
            .with_context(|| format!("could not read session {thread_id}"))?;

        // The context window is only reported per model, so ask for it when the thread has usage.
        let context_window = if response.state.session.context_usage.is_some() {
            connection
                .request("config/read", json!({ "sessionId": thread_id }))
                .await
                .ok()
                .and_then(|value| serde_json::from_value::<ConfigReadResponse>(value).ok())
                .and_then(|response| response.config.active_model)
                .and_then(|model| model.max_context_length)
        } else {
            None
        };

        let (messages, context_usage, title) =
            session::replay_thread(&response.state, context_window);
        Ok(LoadedThread {
            messages,
            context_usage,
            title,
        })
    }

    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle> {
        let cwd = resolve_cwd(working_dir)?;
        Ok(session::spawn(
            SessionConfig {
                command: self.command.clone(),
                args: self.args.clone(),
                cwd,
                thread_id: thread_id.to_owned(),
            },
            self.display_name(),
        ))
    }
}

t2code_harness_acp::define_acp_harness! {
    /// Mistral Vibe through its Agent Client Protocol adapter (`vibe-acp`).
    ///
    /// This is the legacy path: [`MistralVibeHarness`] drives Vibe's own app server and is what
    /// the app registers. The adapter stays reachable for comparing the two backends.
    pub struct MistralVibeAcpHarness {
        id: "mistral-vibe",
        display_name: "Mistral Vibe",
        default_command: "vibe-acp",
        default_args: [],
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use t2code_harness::Harness;

    use super::*;

    #[test]
    fn defaults_to_the_app_server_with_mistral_vibe_identity() {
        let harness = MistralVibeHarness::default();
        assert_eq!(harness.id(), "mistral-vibe");
        assert_eq!(harness.display_name(), "Mistral Vibe");
        assert_eq!(harness.command(), Path::new(DEFAULT_COMMAND));
        assert!(harness.arguments().is_empty());
    }

    #[test]
    fn supports_overriding_the_app_server_command_and_args() {
        let harness =
            MistralVibeHarness::with_command("/opt/vibe/vibe-app-server", ["--cli-plugins"]);
        assert_eq!(harness.id(), "mistral-vibe");
        assert_eq!(harness.command(), Path::new("/opt/vibe/vibe-app-server"));
        assert_eq!(harness.arguments(), &["--cli-plugins".to_owned()]);
    }

    #[test]
    fn the_legacy_acp_wrapper_keeps_the_same_identity() {
        let harness = MistralVibeAcpHarness::default();
        assert_eq!(harness.id(), "mistral-vibe");
        assert_eq!(harness.display_name(), "Mistral Vibe");
        assert_eq!(harness.acp().config().command(), Path::new("vibe-acp"));
    }

    #[tokio::test]
    async fn reports_every_thread_operation_and_steering() {
        let capabilities = MistralVibeHarness::default()
            .capabilities(Path::new("/tmp"))
            .await
            .unwrap();
        assert!(capabilities.list_threads);
        assert!(capabilities.archive_thread);
        assert!(capabilities.fork_thread);
        assert_eq!(capabilities.follow_up, FollowUpSupport::Steer);
    }

    #[test]
    fn maps_the_configured_models_and_their_thinking_levels() {
        let config: ConfigView = serde_json::from_value(json!({
            "activeModel": {
                "alias": "deepseek-v4-1-flash-1017",
                "thinking": "high",
                "thinkingLevels": ["off", "low", "high", "max"],
            },
            "defaultModelAlias": "mistral-large-4-0",
            "models": [
                {
                    "name": "Mistral Large 4",
                    "alias": "mistral-large-4-0",
                    "displayName": "Mistral Large 4",
                    "thinking": "medium",
                    "thinkingLevels": ["low", "medium", "high"],
                },
                {
                    "name": "",
                    "alias": "deepseek-v4-1-flash-1017",
                    "displayName": "",
                    "thinking": "high",
                    "thinkingLevels": [],
                },
            ],
        }))
        .unwrap();

        let catalog = catalog_from(&config);
        assert_eq!(
            catalog.default_settings,
            ModelSettings {
                model: Some("deepseek-v4-1-flash-1017".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].id, "mistral-large-4-0");
        assert_eq!(catalog.models[0].display_name, "Mistral Large 4");
        assert_eq!(
            catalog.models[0].default_reasoning_effort.as_deref(),
            Some("medium")
        );
        assert_eq!(
            catalog.models[0]
                .reasoning_efforts
                .iter()
                .map(|effort| effort.effort.as_str())
                .collect::<Vec<_>>(),
            ["low", "medium", "high"]
        );
        assert_eq!(catalog.models[1].display_name, "deepseek-v4-1-flash-1017");
        assert!(catalog.models[1].reasoning_efforts.is_empty());
    }

    #[test]
    fn maps_a_listed_session_to_a_thread() {
        let harness = MistralVibeHarness::default();
        let thread = harness.thread_from(
            protocol::ListedSession {
                id: "s-1".to_owned(),
                title: Some("  Fix the flaky test  ".to_owned()),
                preview: "flaky test keeps failing".to_owned(),
                updated_at: 1_700_000_000_000,
                cwd: Some("/private/tmp/project".to_owned()),
                model: Some("mistral-large-4-0".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            },
            Path::new("/tmp/project"),
            Path::new("/private/tmp/project"),
        );

        assert_eq!(thread.id, "s-1");
        assert_eq!(thread.harness_id, HarnessId::from("mistral-vibe"));
        assert_eq!(thread.name.as_deref(), Some("Fix the flaky test"));
        assert_eq!(thread.title(), "Fix the flaky test");
        assert_eq!(thread.preview, "flaky test keeps failing");
        assert_eq!(thread.working_dir, Some(PathBuf::from("/tmp/project")));
        assert_eq!(thread.model.as_deref(), Some("mistral-large-4-0"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            thread
                .updated_at
                .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_millis()),
            Some(1_700_000_000_000)
        );
    }

    #[tokio::test]
    #[ignore = "requires vibe-app-server and a Mistral login; exercises the app-server backend live"]
    async fn live_app_server_end_to_end_smoke_test() {
        use t2code_harness::{
            ActivityStatus, ModelCatalog, PromptInput, RunEvent, RunOutcome, ThreadMessageContent,
        };

        let bin =
            std::env::var("VIBE_APP_SERVER_BIN").unwrap_or_else(|_| DEFAULT_COMMAND.to_owned());
        let harness = MistralVibeHarness::with_command(&bin, std::iter::empty::<&str>());
        assert!(
            harness.is_installed(),
            "install Mistral Vibe, or set VIBE_APP_SERVER_BIN"
        );
        let dir = tempfile::tempdir().unwrap();

        // 1. Nothing has run in this folder yet.
        let listed = harness.list_threads(dir.path()).await.unwrap();
        assert!(
            listed.is_empty(),
            "expected no threads in a fresh folder, got {listed:?}"
        );

        // 2. The model catalog and its thinking levels.
        let catalog: ModelCatalog = harness.list_models(dir.path()).await.unwrap();
        assert!(!catalog.models.is_empty(), "expected a model catalog");
        assert!(catalog.default_settings.model.is_some());
        for model in &catalog.models {
            assert!(!model.id.is_empty());
            assert!(!model.display_name.is_empty());
        }
        eprintln!(
            "list_models OK: {} models, default={:?}",
            catalog.models.len(),
            catalog.default_settings
        );

        // 3. A thread the app server only knows by ID has no history yet.
        let created = harness
            .create_thread(dir.path(), &ModelSettings::default())
            .await
            .unwrap();
        assert!(!created.id.is_empty());
        assert!(created.model.is_some());
        let empty = harness.load_thread(dir.path(), &created.id).await.unwrap();
        assert!(empty.messages.is_empty(), "expected an empty thread");
        eprintln!(
            "create_thread OK: id={} model={:?} effort={:?}",
            created.id, created.model, created.reasoning_effort
        );

        // 4. Prompt it, watching the transcript the TUI renders.
        let mut session = harness.open_session(dir.path(), &created.id).await.unwrap();
        session
            .send_prompt(PromptInput {
                prompt: "Write the word ready and nothing else.".to_owned(),
                images: Vec::new(),
                model_settings: catalog.default_settings.clone(),
            })
            .await
            .unwrap();

        let mut assistant = String::new();
        let mut activities = 0_usize;
        let mut outcome = None;
        while let Some(event) = session.next_event().await {
            match event {
                RunEvent::AssistantMessage { text, .. } => assistant = text,
                RunEvent::Activity { activity, .. } => {
                    if activity.status == Some(ActivityStatus::Running) {
                        activities += 1;
                    }
                }
                RunEvent::ThreadTitleChanged(title) => {
                    eprintln!("title: {title:?}");
                }
                RunEvent::Finished(result) => {
                    outcome = Some(result);
                    break;
                }
                _ => {}
            }
        }
        session.close().await;
        assert_eq!(outcome, Some(RunOutcome::Succeeded));
        assert!(
            !assistant.trim().is_empty(),
            "expected an assistant answer, got {assistant:?}"
        );
        eprintln!("turn OK: {assistant:?} ({activities} running activities)");

        // 5. The thread is stored, listed, replayable and archived.
        let listed = harness.list_threads(dir.path()).await.unwrap();
        let stored = listed
            .iter()
            .find(|thread| thread.id == created.id)
            .unwrap_or_else(|| panic!("expected thread {} in {listed:?}", created.id));
        assert_eq!(stored.working_dir.as_deref(), Some(dir.path()));
        assert!(
            stored.model.is_some() && stored.reasoning_effort.is_some(),
            "expected the thread's model and effort, got {stored:?}"
        );

        let loaded = harness.load_thread(dir.path(), &created.id).await.unwrap();
        assert!(
            loaded
                .messages
                .iter()
                .any(|message| matches!(message.content, ThreadMessageContent::Assistant { .. })),
            "expected the assistant answer in the replay, got {loaded:?}"
        );
        eprintln!(
            "load_thread OK: {} messages, usage={:?}, title={:?}",
            loaded.messages.len(),
            loaded.context_usage,
            loaded.title
        );

        harness
            .archive_thread(dir.path(), &created.id)
            .await
            .unwrap();
        let after = harness.list_threads(dir.path()).await.unwrap();
        assert!(
            !after.iter().any(|thread| thread.id == created.id),
            "archived thread still listed"
        );
    }

    #[tokio::test]
    #[ignore = "requires vibe-app-server and a Mistral login; exercises a live tool turn"]
    async fn live_app_server_streams_a_shell_activity() {
        use base64::{Engine, prelude::BASE64_STANDARD};
        use t2code_harness::{
            ActivityStatus, AgentActivityKind, PromptImage, PromptInput, RunEvent, RunOutcome,
        };

        let bin =
            std::env::var("VIBE_APP_SERVER_BIN").unwrap_or_else(|_| DEFAULT_COMMAND.to_owned());
        let harness = MistralVibeHarness::with_command(&bin, std::iter::empty::<&str>());
        assert!(
            harness.is_installed(),
            "install Mistral Vibe, or set VIBE_APP_SERVER_BIN"
        );
        let dir = tempfile::tempdir().unwrap();
        let created = harness
            .create_thread(dir.path(), &ModelSettings::default())
            .await
            .unwrap();

        let mut session = harness.open_session(dir.path(), &created.id).await.unwrap();
        // A 1x1 PNG, so the prompt carries an image the way the TUI sends one.
        let png = BASE64_STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==")
            .unwrap();
        session
            .send_prompt(PromptInput {
                prompt: "Run the bash tool with `echo hello` and tell me the exit status."
                    .to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: png.into(),
                }],
                model_settings: ModelSettings::default(),
            })
            .await
            .unwrap();

        let mut commands = Vec::new();
        let mut files = Vec::new();
        let mut outcome = None;
        while let Some(event) = session.next_event().await {
            match event {
                RunEvent::Activity { activity, .. } => match activity.kind {
                    AgentActivityKind::CommandExecution {
                        command, output, ..
                    } => {
                        if activity.status == Some(ActivityStatus::Completed) {
                            commands.push((command, output));
                        }
                    }
                    AgentActivityKind::FileChange { change } => files.push(change.path),
                    _ => {}
                },
                RunEvent::Finished(result) => {
                    outcome = Some(result);
                    break;
                }
                _ => {}
            }
        }
        session.close().await;

        assert_eq!(outcome, Some(RunOutcome::Succeeded));
        assert!(
            commands
                .iter()
                .any(|(_, output)| output.as_deref().is_some_and(|out| out.contains("hello"))),
            "expected a shell activity with the command output, got {commands:?} and files {files:?}"
        );
        eprintln!("shell activities OK: {commands:?}, files: {files:?}");
    }

    #[test]
    fn treats_blank_session_fields_as_absent() {
        let harness = MistralVibeHarness::default();
        let thread = harness.thread_from(
            protocol::ListedSession {
                id: "s-2".to_owned(),
                title: Some("   ".to_owned()),
                preview: String::new(),
                updated_at: 0,
                cwd: None,
                model: Some("  ".to_owned()),
                reasoning_effort: None,
            },
            Path::new("/tmp/project"),
            Path::new("/private/tmp/project"),
        );
        assert_eq!(thread.name, None);
        assert_eq!(thread.title(), t2code_harness::UNTITLED_THREAD_TITLE);
        assert_eq!(thread.model, None);
        assert_eq!(thread.reasoning_effort, None);
        assert_eq!(thread.working_dir, None);
    }
}
