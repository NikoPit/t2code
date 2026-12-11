mod error;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

pub use error::HarnessError;

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub working_dir: PathBuf,
    pub thread_id: String,
    pub prompt: String,
    pub images: Vec<PromptImage>,
    pub model_settings: ModelSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    pub mime_type: String,
    pub data: std::sync::Arc<[u8]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HarnessId(String);

impl HarnessId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl AsRef<str> for HarnessId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HarnessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for HarnessId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl From<&str> for HarnessId {
    fn from(id: &str) -> Self {
        Self(id.to_owned())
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TranscriptMessageId(String);

impl TranscriptMessageId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for TranscriptMessageId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl From<&str> for TranscriptMessageId {
    fn from(id: &str) -> Self {
        Self(id.to_owned())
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
    WaitingForApproval,
    Cancelling,
    Cancelled,
    Error(String),
    Custom { text: String, show_spinner: bool },
}

impl AgentStatus {
    pub fn text(&self) -> &str {
        match self {
            Self::Starting => "Starting",
            Self::Working => "Working",
            Self::WaitingForApproval => "Waiting for approval",
            Self::Cancelling => "Cancelling",
            Self::Cancelled => "Cancelled",
            Self::Error(text) => text,
            Self::Custom { text, .. } => text,
        }
    }

    pub fn show_spinner(&self) -> bool {
        match self {
            Self::Starting | Self::Working | Self::Cancelling => true,
            Self::WaitingForApproval | Self::Cancelled | Self::Error(_) => false,
            Self::Custom { show_spinner, .. } => *show_spinner,
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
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

pub struct RunHandle {
    events: mpsc::Receiver<RunEvent>,
    cancel: CancellationToken,
    approvals: mpsc::Sender<ApprovalResponse>,
    follow_ups: mpsc::Sender<FollowUpRequest>,
}

impl RunHandle {
    /// Creates a run handle from backend-owned channels and a cancellation token.
    pub fn new(
        events: mpsc::Receiver<RunEvent>,
        cancel: CancellationToken,
        approvals: mpsc::Sender<ApprovalResponse>,
        follow_ups: mpsc::Sender<FollowUpRequest>,
    ) -> Self {
        Self {
            events,
            cancel,
            approvals,
            follow_ups,
        }
    }

    pub async fn next_event(&mut self) -> Option<RunEvent> {
        self.events.recv().await
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Queues a tracked follow-up without waiting for the backend response.
    pub fn queue_follow_up(
        &self,
        id: String,
        text: String,
        images: Vec<PromptImage>,
    ) -> Result<()> {
        self.follow_ups
            .try_send(FollowUpRequest { id, text, images })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => {
                    anyhow::anyhow!("the run has already ended")
                }
                mpsc::error::TrySendError::Full(_) => {
                    anyhow::anyhow!("too many follow-ups are queued")
                }
            })
    }

    pub async fn respond(&self, id: String, decision: ApprovalDecision) -> Result<()> {
        self.approvals
            .send(ApprovalResponse { id, decision })
            .await
            .map_err(|_| anyhow::anyhow!("the run has already ended"))
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[async_trait]
pub trait Harness: Send + Sync {
    fn id(&self) -> &'static str;

    fn display_name(&self) -> &'static str {
        self.id()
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

    async fn start(&self, request: RunRequest) -> Result<RunHandle>;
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
