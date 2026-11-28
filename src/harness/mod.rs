pub mod codex;

use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;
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
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        tool_name: String,
        input: String,
        output: Option<String>,
    },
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

pub(crate) struct ApprovalResponse {
    pub id: String,
    pub decision: ApprovalDecision,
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
    ToolActivity {
        item_id: String,
        tool_name: String,
        input: String,
        output: Option<String>,
        completed: bool,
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
}

impl RunHandle {
    pub(crate) fn new(
        events: mpsc::Receiver<RunEvent>,
        cancel: CancellationToken,
        approvals: mpsc::Sender<ApprovalResponse>,
    ) -> Self {
        Self {
            events,
            cancel,
            approvals,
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
