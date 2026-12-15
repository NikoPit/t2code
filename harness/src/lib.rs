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

#[derive(Debug, Clone)]
pub struct PromptInput {
    pub prompt: String,
    pub images: Vec<PromptImage>,
    pub model_settings: ModelSettings,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessThread {
    pub id: String,
    pub harness_id: HarnessId,
    pub updated_at: Option<SystemTime>,
    pub name: Option<String>,
    pub preview: String,
    pub working_dir: Option<PathBuf>,
    pub model: String,
    pub reasoning_effort: String,
}

impl HarnessThread {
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

/// One line of the transcript: something the agent did.
///
/// This type is a contract, not just a data carrier. A harness builds activities
/// from its backend's events, and every rule below is enforced nowhere else, so
/// the mapping has to honour all of them.
///
/// - **Identity.** An activity has no id of its own: the id travels with it, as
///   the `item_id` of [`RunEvent::Activity`]. Use the backend's call id, plus a
///   discriminator when one call yields several activities (`<call>:file:<path>`
///   for a multi-file edit). The id stays the same while the same activity is
///   updated and differs between activities, because the consumer replaces an
///   entry with a matching id and appends otherwise: a fresh id per update grows
///   one line per update.
/// - **Granularity.** One activity is one line a reader can act on: one command,
///   one file, one query. A call that did three things yields three activities.
/// - **Purity.** Producing activities is a pure function of the backend's
///   snapshot. Resume replays a whole session through the same mapping, so state
///   remembered outside the snapshot makes a reopened transcript differ from the
///   live one.
/// - **Partial payloads.** A backend may open a call before its arguments arrive.
///   Be renderable with empty or null input and refine it on later updates; never
///   require a field the snapshot has not filled in yet.
/// - **Size.** Activities stay in memory for the whole session and are rebuilt on
///   every update. Carry the subject and what fits on screen (a diff, a command
///   transcript), not whole file bodies or raw argument blobs.
/// - **Verbs.** The leading word belongs to the TUI (`activity_action`): a
///   harness supplies subject and body only, and keeps a backend's own wording
///   out of `name` fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentActivity {
    pub status: Option<ActivityStatus>,
    pub kind: AgentActivityKind,
}

/// How far an activity has got.
///
/// `None` rather than a variant means the backend has reported no status yet,
/// and renders like a call that has started. Every activity has to reach a
/// terminal status (`Completed`, `Failed`, `Denied`, `Cancelled`); a call the
/// backend never finishes leaves the session looking busy for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityStatus {
    Running,
    Completed,
    Failed,
    Denied,
    Cancelled,
}

/// What the agent did.
///
/// Pick a variant by the act, not by the backend's wording: `Read` for content
/// the agent looked at, `Search` for a query, `Fetch` for a URL. `ToolCall` is
/// the fallback for calls that genuinely have no better home, and a growing
/// number of calls landing there is the signal that a variant is missing rather
/// than that the calls are unusual.
///
/// Each variant documents three things: when to emit it, which field is the
/// subject the reader sees after the verb, and where the body comes from. In
/// every variant `input` is the call's raw arguments: it is not the subject, and
/// it is not shown on the line (see `render_activity` for the current gap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentActivityKind {
    /// A shell command the agent ran. Emit one per command.
    ///
    /// Subject: `display_command`, else `command`. Body: `output`, with the exit
    /// code appended when it is non-zero. Background process control (`start`,
    /// `stop`, `output`, `list`, `write`) is not a command and does not belong
    /// here.
    CommandExecution {
        /// Original command reported by the backend, including execution wrappers.
        command: String,
        /// Optional backend-provided display text. Use `command` when absent.
        display_command: Option<String>,
        output: Option<String>,
        exit_code: Option<i32>,
    },
    /// A file the agent created, changed, deleted, or renamed. Emit one per file:
    /// a call touching three files yields three activities with distinct ids.
    ///
    /// Subject: the path, with the destination when renamed. Body: the diff.
    FileChange {
        change: FileChange,
    },
    /// Content the agent looked at: a file, a resource, a log.
    ///
    /// Subject: `name`, the path or identifier the reader recognises. Body:
    /// `output`.
    Read {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// A query the agent ran: a grep, a search over files, a web search.
    ///
    /// Subject: `name`. Body: `output`.
    Search {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// A URL the agent fetched.
    ///
    /// Subject: `name`. Body: `output`.
    Fetch {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// A tool of an MCP server.
    ///
    /// Subject: `server.tool`. Body: `output`. Identity is the backend's: an
    /// adapter whose naming differs from the shared `mcp__server__tool`
    /// convention translates it in its own crate.
    McpCall {
        server: String,
        tool: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// A call that is none of the above.
    ///
    /// Subject: `name`, the programmatic tool name. Body: `output`. This is why
    /// `name` must be a name and never a backend sentence carrying its own verb
    /// and arguments: `Called Loading skill: vibe:vibe {"name":"vibe:vibe"}` is
    /// what the fallback produces when it is.
    #[allow(dead_code)]
    ToolCall {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// Reasoning the agent streamed while working on a turn. Rendered as prose
    /// rather than as an activity line, so it has no subject and no verb.
    Thinking {
        text: String,
    },
    /// The agent compacted its context.
    ///
    /// No subject. Body: `summary`, then `error` when the compaction failed.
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

/// A message sent to an active run as a follow-up.
pub struct FollowUpRequest {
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

#[derive(Debug, Clone)]
pub enum RunEvent {
    Status(AgentStatus),
    ContextUsageUpdate(ContextUsage),
    ThreadIdChanged(String),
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
    /// An activity to show, or to replace when `item_id` already names one.
    ///
    /// `item_id` is the activity's identity: reuse it to update an activity, use
    /// a new one per activity. [`AgentActivity`] documents what the activity
    /// itself has to guarantee.
    Activity {
        item_id: TranscriptMessageId,
        activity: AgentActivity,
    },
    /// Removes an activity that a backend update no longer represents.
    ActivityRemoved {
        item_id: TranscriptMessageId,
    },
    /// The backend accepted a follow-up for the active run.
    FollowUpAccepted {
        id: String,
        text: String,
    },
    /// The backend rejected a follow-up for the active run.
    FollowUpRejected {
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
    FollowUp(FollowUpRequest),
    Approval(ApprovalResponse),
    Elicitation(ElicitationResponse),
    CancelTurn,
    Close {
        done: oneshot::Sender<()>,
    },
}

const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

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
    supports_follow_ups: bool,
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
            supports_follow_ups: true,
        }
    }

    /// Configures whether [`Self::queue_follow_up`] accepts follow-up messages.
    #[must_use]
    pub fn with_follow_ups(mut self, enabled: bool) -> Self {
        self.supports_follow_ups = enabled;
        self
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

    /// Queues a tracked follow-up without waiting for the backend response.
    pub fn queue_follow_up(
        &self,
        id: String,
        text: String,
        images: Vec<PromptImage>,
    ) -> Result<()> {
        if !self.supports_follow_ups {
            anyhow::bail!("follow-up messages are not supported");
        }
        self.commands
            .send(SessionCommand::FollowUp(FollowUpRequest {
                id,
                text,
                images,
            }))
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
    ) -> Result<HarnessThread>;

    async fn archive_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()>;

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<LoadedThread>;

    /// Creates a new backend session by forking the given thread.
    async fn fork_thread(&self, _working_dir: &Path, _thread_id: &str) -> Result<String> {
        anyhow::bail!("{} does not support forking sessions", self.display_name());
    }

    /// Opens a persistent session handle for the given thread.
    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle>;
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
