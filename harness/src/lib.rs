mod error;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

pub use error::HarnessError;

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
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
        change: FileChange,
    },
    // Named calls represent built-in tools such as Claude Code's Edit or Pi's read.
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
            Self::Cancelling => "Cancelling",
            Self::Custom { text, .. } => text,
        }
    }

    pub fn show_spinner(&self) -> bool {
        match self {
            Self::Starting | Self::Working | Self::RunningInBackground | Self::Cancelling => true,
            Self::WaitingForApproval => false,
            Self::Custom { show_spinner, .. } => *show_spinner,
        }
    }
}

#[derive(Debug, Clone)]
pub enum RunEvent {
    Status(AgentStatus),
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
    Activity {
        item_id: TranscriptMessageId,
        activity: AgentActivity,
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
    CancelTurn,
    Close {
        done: oneshot::Sender<()>,
    },
}

const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub enum FollowUpMode {
    Disabled,
    #[default]
    Immediate,
    /// Dispatch one follow-up after each successful turn.
    Queued,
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
    follow_up_mode: FollowUpMode,
    queued: VecDeque<FollowUpRequest>,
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
            follow_up_mode: FollowUpMode::default(),
            queued: VecDeque::new(),
        }
    }

    /// Configures when the backend receives follow-up commands.
    #[must_use]
    pub fn with_follow_ups(mut self, mode: FollowUpMode) -> Self {
        self.follow_up_mode = mode;
        self
    }

    pub async fn next_event(&mut self) -> Option<RunEvent> {
        loop {
            let event = self.events.recv().await;
            if matches!(event, Some(RunEvent::Finished(RunOutcome::Succeeded)))
                && let Some(next) = self.queued.pop_front()
            {
                // Keep the UI in the active turn until the queue drains.
                if self.commands.send(SessionCommand::FollowUp(next)).is_err() {
                    self.queued.clear();
                    return Some(RunEvent::Finished(RunOutcome::Failed(
                        HarnessError::Disconnected,
                    )));
                }
                continue;
            }
            if matches!(event, Some(RunEvent::Finished(_)) | None) {
                self.queued.clear();
            }
            return event;
        }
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
    pub fn cancel_turn(&mut self) -> bool {
        self.queued.clear();
        self.commands.send(SessionCommand::CancelTurn).is_ok()
    }

    /// Queues a tracked follow-up without waiting for the backend response.
    pub fn queue_follow_up(
        &mut self,
        id: String,
        text: String,
        images: Vec<PromptImage>,
    ) -> Result<()> {
        let request = FollowUpRequest { id, text, images };
        match self.follow_up_mode {
            FollowUpMode::Disabled => anyhow::bail!("follow-up messages are not supported"),
            FollowUpMode::Immediate => self
                .commands
                .send(SessionCommand::FollowUp(request))
                .map_err(|_| anyhow::anyhow!("the session has already ended")),
            FollowUpMode::Queued => {
                if self.commands.is_closed() {
                    anyhow::bail!("the session has already ended");
                }
                self.queued.push_back(request);
                Ok(())
            }
        }
    }

    /// Responds to an approval request from either the active turn or a background task.
    pub async fn respond(&self, id: String, decision: ApprovalDecision) -> Result<()> {
        self.commands
            .send(SessionCommand::Approval(ApprovalResponse { id, decision }))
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

    async fn delete_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()>;

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>>;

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

    #[tokio::test]
    async fn follow_up_queued_after_backend_completion_runs_before_finished_is_observed() {
        let (events, rx) = mpsc::channel(2);
        let (tx, mut commands) = mpsc::unbounded_channel();
        let mut session = SessionHandle::new(rx, tx, CancellationToken::new())
            .with_follow_ups(FollowUpMode::Queued);
        events
            .send(RunEvent::Finished(RunOutcome::Succeeded))
            .await
            .unwrap();
        session
            .queue_follow_up("id".into(), "next".into(), vec![])
            .unwrap();
        assert!(commands.try_recv().is_err());
        events
            .send(RunEvent::Status(AgentStatus::Starting))
            .await
            .unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(RunEvent::Status(AgentStatus::Starting))
        ));
        assert!(
            matches!(commands.try_recv(), Ok(SessionCommand::FollowUp(request)) if request.text == "next")
        );
    }

    #[tokio::test]
    async fn stopped_turns_do_not_send_queued_follow_ups_on_later_success() {
        for outcome in [
            RunOutcome::Cancelled,
            RunOutcome::Failed(HarnessError::Disconnected),
            RunOutcome::Succeeded,
        ] {
            let (events, rx) = mpsc::channel(2);
            let (tx, mut commands) = mpsc::unbounded_channel();
            let mut session = SessionHandle::new(rx, tx, CancellationToken::new())
                .with_follow_ups(FollowUpMode::Queued);
            session
                .queue_follow_up("id".into(), "next".into(), vec![])
                .unwrap();
            events
                .send(RunEvent::Finished(outcome.clone()))
                .await
                .unwrap();
            if outcome == RunOutcome::Succeeded {
                // Cancellation raced with a successful response already in the channel.
                assert!(session.cancel_turn());
                assert!(matches!(
                    commands.try_recv(),
                    Ok(SessionCommand::CancelTurn)
                ));
            }
            events
                .send(RunEvent::Finished(RunOutcome::Succeeded))
                .await
                .unwrap();
            drop(events);
            assert!(
                matches!(session.next_event().await, Some(RunEvent::Finished(actual)) if actual == outcome)
            );
            assert!(matches!(
                session.next_event().await,
                Some(RunEvent::Finished(RunOutcome::Succeeded))
            ));
            assert!(commands.try_recv().is_err());
        }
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
        ) -> Result<HarnessThread> {
            Err(HarnessError::NotInstalled.into())
        }

        async fn delete_thread(&self, _working_dir: &Path, _thread_id: &str) -> Result<()> {
            Ok(())
        }

        async fn load_thread(
            &self,
            _working_dir: &Path,
            _thread_id: &str,
        ) -> Result<Vec<ThreadMessage>> {
            Ok(Vec::new())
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
