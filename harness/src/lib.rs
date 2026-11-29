#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub working_dir: PathBuf,
    pub thread_id: String,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessThread {
    pub id: String,
    pub name: Option<String>,
    pub preview: String,
    pub working_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMessage {
    pub id: String,
    pub content: ThreadMessageContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadMessageContent {
    User { text: String },
    Assistant { text: String },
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
        command: String,
        output: Option<String>,
        exit_code: Option<i32>,
    },
    FileChange {
        changes: Vec<FileChange>,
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
    pub text: String,
    response: oneshot::Sender<std::result::Result<(), String>>,
}

impl FollowUpRequest {
    /// Creates a follow-up request and the receiver for its backend result.
    pub fn new(text: String) -> (Self, oneshot::Receiver<std::result::Result<(), String>>) {
        let (response, result) = oneshot::channel();
        (Self { text, response }, result)
    }

    /// Reports whether the backend accepted this follow-up.
    pub fn complete(self, result: std::result::Result<(), String>) {
        let _ = self.response.send(result);
    }
}

#[derive(Debug, Clone)]
pub enum RunEvent {
    Status(String),
    ThreadIdChanged(String),
    /// Incremental assistant text that the consumer should append to the item.
    AssistantTextDelta {
        item_id: String,
        delta: String,
    },
    /// Complete assistant text for an item, replacing any streamed text for that item.
    AssistantMessage {
        item_id: String,
        text: String,
    },
    Activity {
        item_id: String,
        activity: AgentActivity,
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
    Failed(String),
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

    pub async fn respond(&self, id: String, decision: ApprovalDecision) -> Result<()> {
        self.approvals
            .send(ApprovalResponse { id, decision })
            .await
            .map_err(|_| anyhow::anyhow!("the run has already ended"))
    }

    /// Sends a follow-up to the active run and waits for the backend response.
    pub async fn send_follow_up(&self, text: String) -> Result<()> {
        let (request, response) = FollowUpRequest::new(text);
        self.follow_ups
            .send(request)
            .await
            .map_err(|_| anyhow::anyhow!("the run has already ended"))?;
        response
            .await
            .map_err(|_| anyhow::anyhow!("the run ended before sending the follow-up"))?
            .map_err(anyhow::Error::msg)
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

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>>;

    async fn create_thread(&self, working_dir: &Path) -> Result<HarnessThread>;

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>>;

    async fn start(&self, request: RunRequest) -> Result<RunHandle>;
}
