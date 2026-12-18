mod elicitation;
mod error;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

pub use elicitation::{
    ElicitationAction, ElicitationCustomAnswer, ElicitationField, ElicitationFieldKind,
    ElicitationForm, ElicitationMode, ElicitationOption, ElicitationRequest, ElicitationResponse,
    ElicitationStringFormat, ElicitationUrl, ElicitationValue,
};
pub use error::HarnessError;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::Result;
use async_trait::async_trait;
use derive_more::{AsRef, Display, From};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// Controls how a harness backend handles tool approvals and sandbox permissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Restrict to read-only operations; writes and modifications require approval.
    ReadOnly,
    /// Automatically allow edits and commands within the workspace; ask for approval for
    /// out-of-workspace or risky actions.
    #[default]
    Auto,
    /// Unrestricted access without sandbox or approval prompts.
    FullAccess,
}

#[derive(Debug, Clone)]
pub struct PromptInput {
    pub prompt: String,
    pub images: Vec<PromptImage>,
    pub model_settings: ModelSettings,
    pub permission_mode: PermissionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    pub mime_type: String,
    pub data: std::sync::Arc<[u8]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSettings {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningEffort {
    pub effort: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessModel {
    pub id: String,
    pub display_name: String,
    pub reasoning_efforts: Vec<ReasoningEffort>,
    pub default_reasoning_effort: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalog {
    pub models: Vec<HarnessModel>,
    pub default_settings: ModelSettings,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsage {
    pub used: u64,
    pub size: u64,
    pub cost: Option<ContextCost>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedThread {
    pub messages: Vec<ThreadMessage>,
    pub context_usage: Option<ContextUsage>,
    /// Title the harness reported while loading history, when it reported one.
    pub title: Option<String>,
    /// When `true`, the backend reports a turn is already running on this thread and the app
    /// should immediately attach a session.
    pub active_turn: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextCost {
    pub amount: f64,
    pub currency: String,
}

/// Identifies a registered harness (for example, `"codex"` or `"antigravity"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Display, AsRef, From, Serialize, Deserialize)]
#[as_ref(str)]
#[from(forward)]
pub struct HarnessId(String);

impl HarnessId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl PartialEq<str> for HarnessId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for HarnessId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// Title shown for a thread the harness has not named yet.
pub const UNTITLED_THREAD_TITLE: &str = "Untitled";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessThread {
    pub id: String,
    pub harness_id: HarnessId,
    pub updated_at: Option<SystemTime>,
    pub name: Option<String>,
    /// First user message, matched by thread search.
    pub preview: String,
    pub working_dir: Option<PathBuf>,
    pub model: String,
    pub reasoning_effort: String,
}

impl HarnessThread {
    /// Title to display: the name the harness gave the thread, or a placeholder until it names one.
    pub fn title(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(UNTITLED_THREAD_TITLE)
    }

    /// Returns `true` when two thread records refer to the same harness thread and working directory.
    pub fn same_thread(&self, other: &Self) -> bool {
        self.harness_id == other.harness_id
            && self.id == other.id
            && self.working_dir == other.working_dir
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMessage {
    pub id: TranscriptMessageId,
    pub content: ThreadMessageContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, From)]
#[from(forward)]
pub struct TranscriptMessageId(String);

impl TranscriptMessageId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadMessageContent {
    User {
        text: String,
        images: Vec<PromptImage>,
    },
    Assistant {
        text: String,
    },
    Activity(AgentActivity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentActivity {
    pub status: Option<ActivityStatus>,
    pub kind: AgentActivityKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityStatus {
    Running,
    Completed,
    Failed,
    Denied,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentActivityKind {
    CommandExecution {
        /// Original command reported by the backend, including execution wrappers.
        command: String,
        /// Optional backend-provided display text. Use `command` when absent.
        display_command: Option<String>,
        output: Option<String>,
        exit_code: Option<i32>,
    },
    FileChange {
        changes: Vec<FileChange>,
    },
    Search {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    Read {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    Fetch {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    #[allow(dead_code)]
    ToolCall {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    McpCall {
        server: String,
        tool: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// Reasoning the agent streamed while working on a turn.
    Thinking {
        text: String,
    },
    ContextCompaction {
        summary: String,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
    pub diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed { to: String },
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub id: String,
    pub description: String,
}

#[derive(Debug, Clone, Copy)]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// An approval decision sent from a run handle to its backend.
pub struct ApprovalResponse {
    pub id: String,
    pub decision: ApprovalDecision,
}

/// A message injected into a session's active run, steering it.
pub struct SteerRequest {
    /// Identifies the submission for its acceptance or rejection event.
    pub id: String,
    pub text: String,
    pub images: Vec<PromptImage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStatus {
    Starting,
    Working,
    RunningInBackground,
    WaitingForApproval,
    WaitingForInput,
    Cancelling,
    Custom { text: String, show_spinner: bool },
}

impl AgentStatus {
    pub fn text(&self) -> &str {
        match self {
            Self::Starting => "Starting",
            Self::Working => "Working",
            Self::RunningInBackground => "Running in background",
            Self::WaitingForApproval => "Waiting for approval",
            Self::WaitingForInput => "Waiting for input",
            Self::Cancelling => "Cancelling",
            Self::Custom { text, .. } => text,
        }
    }

    pub fn show_spinner(&self) -> bool {
        match self {
            Self::Starting | Self::Working | Self::RunningInBackground | Self::Cancelling => true,
            Self::WaitingForApproval | Self::WaitingForInput => false,
            Self::Custom { show_spinner, .. } => *show_spinner,
        }
    }
}

/// Per-session event delivered through an open [`SessionHandle`].
///
/// Covers turn output, activities, approvals, elicitations, and in-session thread updates.
/// For harness-wide, out-of-session notifications, see [`HarnessEvent`].
#[derive(Debug, Clone)]
pub enum RunEvent {
    Status(AgentStatus),
    ContextUsageUpdate(ContextUsage),
    ThreadIdChanged(String),
    /// Title the harness reports for the thread. `None` clears a title set earlier.
    ThreadTitleChanged(Option<String>),
    /// Incremental assistant text that the consumer should append to the item.
    AssistantTextDelta {
        item_id: TranscriptMessageId,
        delta: String,
    },
    /// Complete assistant text for an item, replacing any streamed text for that item.
    AssistantMessage {
        item_id: TranscriptMessageId,
        text: String,
    },
    /// A user message to append without sending another prompt.
    UserMessage {
        text: String,
    },
    Activity {
        item_id: TranscriptMessageId,
        activity: AgentActivity,
    },
    /// Removes an activity that a backend update no longer represents.
    ActivityRemoved {
        item_id: TranscriptMessageId,
    },
    /// The backend injected a steer into the active run.
    SteerAccepted {
        id: String,
        text: String,
    },
    /// The backend rejected a steer for the active run.
    SteerRejected {
        id: String,
        error: HarnessError,
    },
    Diagnostic(String),
    ApprovalRequired(ApprovalRequest),
    ApprovalResolved {
        id: String,
    },
    ElicitationRequired(ElicitationRequest),
    ElicitationResolved {
        id: String,
    },
    Finished(RunOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Succeeded,
    Failed(HarnessError),
    Cancelled,
}

/// Requests from the app to a backend's session task, sent through a [`SessionHandle`].
///
/// Backends receive these on the channel passed to [`SessionHandle::new`].
pub enum SessionCommand {
    Prompt {
        input: PromptInput,
        ack: oneshot::Sender<Result<()>>,
    },
    Steer(SteerRequest),
    Approval(ApprovalResponse),
    Elicitation(ElicitationResponse),
    CancelTurn,
    Fork {
        ack: oneshot::Sender<Result<String>>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
}

const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Session-scoped capabilities a caller can query via [`SessionHandle::capabilities`]
/// before acting, so it can avoid attempting an operation the backend cannot perform.
///
/// All flags default to `false`: a backend opts in per feature, so one that forgets
/// fails loudly at call time instead of silently dropping the request. Request-driven
/// features (approvals, elicitations, images in prompts) need no flags because the
/// backend simply never sends those events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Whether [`SessionHandle::steer`] accepts steers for the active run.
    pub steering: bool,
    /// Whether [`SessionHandle::fork`] forks the session on its own connection.
    pub forking: bool,
}

/// Persistent handle to an open thread session.
///
/// A single `SessionHandle` spans multiple prompt turns and receives post-turn
/// updates and approval requests while the session stays open. Calling
/// [`Self::cancel_turn`] requests cancellation of ongoing work. Calling [`Self::close`]
/// or dropping the handle tears down the session.
pub struct SessionHandle {
    events: mpsc::Receiver<RunEvent>,
    commands: mpsc::UnboundedSender<SessionCommand>,
    shutdown: CancellationToken,
    capabilities: Capabilities,
}

impl SessionHandle {
    /// Creates a session handle from backend-owned event/command channels and a shutdown token.
    pub fn new(
        events: mpsc::Receiver<RunEvent>,
        commands: mpsc::UnboundedSender<SessionCommand>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            events,
            commands,
            shutdown,
            capabilities: Capabilities::default(),
        }
    }

    /// Configures the session's [`Capabilities`]. All flags default to `false`:
    /// a backend that supports a feature opts in here, so one that forgets
    /// fails loudly at call time instead of silently dropping the request.
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Returns the capabilities this session opted into, for callers to query before acting.
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    pub async fn next_event(&mut self) -> Option<RunEvent> {
        self.events.recv().await
    }

    pub fn poll_next_event(
        &mut self,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<RunEvent>> {
        self.events.poll_recv(context)
    }

    /// Sends a prompt turn to this session and waits for the backend to accept it.
    pub async fn send_prompt(&self, input: PromptInput) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::Prompt { input, ack: ack_tx })
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?;
        ack_rx
            .await
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?
    }

    /// Requests cancellation without closing the session. Returns whether the command was sent.
    pub fn cancel_turn(&self) -> bool {
        self.commands.send(SessionCommand::CancelTurn).is_ok()
    }

    /// Injects a tracked steer without waiting for the backend to confirm it.
    pub fn steer(&self, id: String, text: String, images: Vec<PromptImage>) -> Result<()> {
        if !self.capabilities.steering {
            anyhow::bail!("this harness does not support steering");
        }
        self.commands
            .send(SessionCommand::Steer(SteerRequest { id, text, images }))
            .map_err(|_| anyhow::anyhow!("the session has already ended"))
    }

    /// Responds to an approval request from either the active turn or a background task.
    pub async fn respond(&self, id: String, decision: ApprovalDecision) -> Result<()> {
        self.commands
            .send(SessionCommand::Approval(ApprovalResponse { id, decision }))
            .map_err(|_| anyhow::anyhow!("the session has already ended"))
    }

    /// Responds to a structured request from the backend.
    pub async fn respond_elicitation(&self, id: String, action: ElicitationAction) -> Result<()> {
        self.commands
            .send(SessionCommand::Elicitation(ElicitationResponse {
                id,
                action,
            }))
            .map_err(|_| anyhow::anyhow!("the session has already ended"))
    }

    /// Forks this session on its own connection and returns the new thread ID.
    pub async fn fork(&self) -> Result<String> {
        if !self.capabilities.forking {
            anyhow::bail!("this harness does not support forking");
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::Fork { ack: ack_tx })
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?;
        ack_rx
            .await
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?
    }

    /// Gracefully closes the session and waits briefly for backend cleanup.
    pub async fn close(self) {
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .commands
            .send(SessionCommand::Close { done: done_tx })
            .is_ok()
        {
            let _ = timeout(SESSION_CLOSE_TIMEOUT, done_rx).await;
        }
        self.shutdown.cancel();
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Harness-wide, out-of-session notification pushed by a backend.
///
/// Delivered through [`Harness::subscribe`] for thread index and lifecycle changes regardless of
/// whether any [`SessionHandle`] is open. For per-session turn events, see [`RunEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessEvent {
    /// A thread was created or updated on the backend.
    ThreadUpdated(HarnessThread),
    /// A thread was removed or archived on the backend.
    ThreadRemoved {
        harness_id: HarnessId,
        thread_id: String,
    },
}

#[async_trait]
pub trait Harness: Send + Sync {
    fn id(&self) -> &'static str;

    fn display_name(&self) -> &'static str {
        self.id()
    }

    /// Returns whether the harness backend is installed and available on this machine.
    fn is_installed(&self) -> bool {
        true
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>>;

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog>;

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
        permission_mode: PermissionMode,
    ) -> Result<HarnessThread>;

    async fn archive_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()>;

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<LoadedThread>;

    /// Opens a persistent session handle for the given thread.
    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle>;

    /// Subscribes to harness-wide [`HarnessEvent`]s, when supported by the backend.
    ///
    /// Per-session [`RunEvent`]s are delivered through [`SessionHandle`] instead.
    fn subscribe(&self) -> Option<mpsc::Receiver<HarnessEvent>> {
        None
    }

    /// Gracefully terminates any persistent backend resources (such as a shared app server).
    async fn shutdown(&self);
}

/// Ordered collection of harnesses available to the application.
///
/// The first registered harness acts as the default when no explicit harness is selected.
#[derive(Clone, Default)]
pub struct HarnessRegistry {
    harnesses: Vec<Arc<dyn Harness>>,
}

impl HarnessRegistry {
    #[must_use]
    pub fn new(harnesses: Vec<Arc<dyn Harness>>) -> Self {
        Self { harnesses }
    }

    /// Appends a harness to the registry, preserving registration order.
    #[must_use]
    pub fn with(mut self, harness: impl Harness + 'static) -> Self {
        self.harnesses.push(Arc::new(harness));
        self
    }

    /// Appends a harness to the registry only if [`Harness::is_installed`] returns `true`.
    #[must_use]
    pub fn with_if_installed(self, harness: impl Harness + 'static) -> Self {
        if harness.is_installed() {
            self.with(harness)
        } else {
            self
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Harness>> {
        self.harnesses.iter()
    }

    pub fn as_slice(&self) -> &[Arc<dyn Harness>] {
        &self.harnesses
    }

    pub fn is_empty(&self) -> bool {
        self.harnesses.is_empty()
    }

    pub fn len(&self) -> usize {
        self.harnesses.len()
    }
}

/// One or more harnesses that can list threads/models and execute thread operations.
pub trait HarnessSet: Send + Sync {
    /// Returns all available harnesses in registration order.
    fn harnesses(&self) -> Vec<&dyn Harness>;

    /// Looks up a harness by its identifier.
    fn harness(&self, id: &HarnessId) -> Option<&dyn Harness> {
        self.harnesses()
            .into_iter()
            .find(|harness| harness.id() == id.as_str())
    }

    /// Returns the first registered harness, or `None` if no harnesses are configured.
    fn default_harness(&self) -> Option<&dyn Harness> {
        self.harnesses().into_iter().next()
    }

    /// Resolves `id` to a registered harness, falling back to [`Self::default_harness`] when
    /// `id` is `None` or empty.
    ///
    /// Returns an error if a non-empty `id` does not match any registered harness, or if the
    /// set is empty.
    fn resolve_harness(&self, id: Option<&HarnessId>) -> Result<&dyn Harness> {
        match id.filter(|id| !id.is_empty()) {
            Some(id) => self
                .harness(id)
                .ok_or_else(|| anyhow::anyhow!("Unknown harness '{id}'")),
            None => self
                .default_harness()
                .ok_or_else(|| anyhow::anyhow!("No harnesses configured")),
        }
    }
}

impl<H: Harness> HarnessSet for H {
    fn harnesses(&self) -> Vec<&dyn Harness> {
        vec![self]
    }
}

impl HarnessSet for HarnessRegistry {
    fn harnesses(&self) -> Vec<&dyn Harness> {
        self.harnesses.iter().map(Arc::as_ref).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_handle(
        capabilities: Capabilities,
    ) -> (SessionHandle, mpsc::UnboundedReceiver<SessionCommand>) {
        let (_event_tx, event_rx) = mpsc::channel(1);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        (
            SessionHandle::new(event_rx, cmd_tx, CancellationToken::new())
                .with_capabilities(capabilities),
            cmd_rx,
        )
    }

    #[test]
    fn capabilities_default_to_all_false() {
        assert_eq!(
            Capabilities::default(),
            Capabilities {
                steering: false,
                forking: false,
            }
        );
    }

    #[test]
    fn capabilities_reports_what_the_backend_opted_into() {
        let capabilities = Capabilities {
            steering: true,
            forking: true,
        };
        let (handle, _cmd_rx) = session_handle(capabilities);
        assert_eq!(handle.capabilities(), capabilities);
    }

    #[test]
    fn steer_bails_before_contacting_the_backend_when_not_opted_in() {
        let (handle, mut cmd_rx) = session_handle(Capabilities::default());

        let error = handle
            .steer("steer-1".to_owned(), "continue".to_owned(), Vec::new())
            .unwrap_err();

        assert_eq!(error.to_string(), "this harness does not support steering");
        assert!(cmd_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn fork_bails_before_contacting_the_backend_when_not_opted_in() {
        let (handle, mut cmd_rx) = session_handle(Capabilities::default());

        let error = handle.fork().await.unwrap_err();

        assert_eq!(error.to_string(), "this harness does not support forking");
        assert!(cmd_rx.try_recv().is_err());
    }

    struct StubHarness {
        id: &'static str,
        installed: bool,
    }

    #[async_trait]
    impl Harness for StubHarness {
        fn id(&self) -> &'static str {
            self.id
        }

        fn is_installed(&self) -> bool {
            self.installed
        }

        async fn list_threads(&self, _working_dir: &Path) -> Result<Vec<HarnessThread>> {
            Ok(Vec::new())
        }

        async fn list_models(&self, _working_dir: &Path) -> Result<ModelCatalog> {
            Ok(ModelCatalog {
                models: Vec::new(),
                default_settings: ModelSettings::default(),
            })
        }

        async fn create_thread(
            &self,
            _working_dir: &Path,
            _settings: &ModelSettings,
            _permission_mode: PermissionMode,
        ) -> Result<HarnessThread> {
            Err(HarnessError::NotInstalled.into())
        }

        async fn archive_thread(&self, _working_dir: &Path, _thread_id: &str) -> Result<()> {
            Ok(())
        }

        async fn load_thread(&self, _working_dir: &Path, _thread_id: &str) -> Result<LoadedThread> {
            Ok(LoadedThread::default())
        }

        async fn open_session(
            &self,
            _working_dir: &Path,
            _thread_id: &str,
        ) -> Result<SessionHandle> {
            Err(HarnessError::NotInstalled.into())
        }

        async fn shutdown(&self) {}
    }

    #[test]
    fn with_if_installed_keeps_only_installed_harnesses_in_order() {
        let registry = HarnessRegistry::default()
            .with_if_installed(StubHarness {
                id: "missing",
                installed: false,
            })
            .with_if_installed(StubHarness {
                id: "first",
                installed: true,
            })
            .with_if_installed(StubHarness {
                id: "second",
                installed: true,
            });

        let ids = registry
            .harnesses()
            .into_iter()
            .map(Harness::id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first", "second"]);
        assert_eq!(registry.default_harness().map(Harness::id), Some("first"));
    }

    #[test]
    fn is_not_installed_matches_direct_and_wrapped_errors() {
        let direct = anyhow::Error::from(HarnessError::NotInstalled);
        assert!(HarnessError::is_not_installed(&direct));

        let wrapped = anyhow::Error::from(HarnessError::NotInstalled).context("listing failed");
        assert!(HarnessError::is_not_installed(&wrapped));

        let other = anyhow::Error::from(HarnessError::Timeout);
        assert!(!HarnessError::is_not_installed(&other));
    }
}
