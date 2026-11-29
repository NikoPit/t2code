use std::{collections::VecDeque, path::PathBuf};

use super::{App, status::StatusMessage};
#[cfg(test)]
use crate::harness::AgentActivityKind;
use crate::harness::{
    AgentActivity, ApprovalDecision, ApprovalRequest, Harness, HarnessThread, RunEvent, RunHandle,
    RunOutcome, RunRequest, ThreadMessage, ThreadMessageContent,
};

#[derive(Debug, Clone)]
pub(crate) struct TranscriptEntry {
    pub(crate) id: String,
    pub(crate) content: TranscriptContent,
}

#[derive(Debug, Clone)]
pub(crate) enum TranscriptContent {
    User { text: String },
    Assistant { text: String },
    Activity(AgentActivity),
    System { text: String },
}

impl TranscriptEntry {
    #[cfg(test)]
    pub(crate) fn primary_text(&self) -> &str {
        match &self.content {
            TranscriptContent::User { text }
            | TranscriptContent::Assistant { text }
            | TranscriptContent::System { text } => text,
            TranscriptContent::Activity(activity) => match &activity.kind {
                AgentActivityKind::CommandExecution { command, .. } => command,
                AgentActivityKind::FileChange { changes } => changes
                    .first()
                    .map(|change| change.path.as_str())
                    .unwrap_or_default(),
                AgentActivityKind::ToolCall { name, .. } => name,
                AgentActivityKind::McpCall { tool, .. } => tool,
            },
        }
    }
}

pub(crate) struct Conversation {
    pub(crate) current_thread: Option<HarnessThread>,
    pub(crate) transcript: Vec<TranscriptEntry>,
    pub(crate) active_run: Option<RunHandle>,
    pub(crate) status: Option<StatusMessage>,
    pub(crate) approvals: VecDeque<ApprovalRequest>,
}

impl Conversation {
    pub(crate) fn new() -> Self {
        Self {
            current_thread: None,
            transcript: Vec::new(),
            active_run: None,
            status: None,
            approvals: VecDeque::new(),
        }
    }

    pub(crate) fn open(&mut self, thread: HarnessThread, messages: Vec<ThreadMessage>) {
        self.current_thread = Some(thread);
        self.transcript = messages
            .into_iter()
            .map(|message| {
                let content = match message.content {
                    ThreadMessageContent::User { text } => TranscriptContent::User { text },
                    ThreadMessageContent::Assistant { text } => {
                        TranscriptContent::Assistant { text }
                    }
                    ThreadMessageContent::Activity(activity) => {
                        TranscriptContent::Activity(activity)
                    }
                };
                TranscriptEntry {
                    id: message.id,
                    content,
                }
            })
            .collect();
        self.approvals.clear();
        self.status = None;
    }

    fn push_entry(&mut self, entry: TranscriptEntry) {
        if let Some(existing) = self
            .transcript
            .iter_mut()
            .find(|existing| existing.id == entry.id)
        {
            *existing = entry;
        } else {
            self.transcript.push(entry);
        }
    }

    fn append_assistant_delta(&mut self, item_id: String, delta: String) {
        if let Some(entry) = self.transcript.iter_mut().find(|entry| entry.id == item_id) {
            match &mut entry.content {
                TranscriptContent::Assistant { text } => text.push_str(&delta),
                _ => {
                    entry.content = TranscriptContent::Assistant { text: delta };
                }
            }
        } else {
            self.transcript.push(TranscriptEntry {
                id: item_id,
                content: TranscriptContent::Assistant { text: delta },
            });
        }
    }

    fn apply_run_event(&mut self, event: RunEvent) {
        match event {
            RunEvent::Status(status) => self.status = Some(StatusMessage::info(status)),
            RunEvent::ThreadIdChanged(id) => {
                if let Some(thread) = &mut self.current_thread {
                    thread.id = id;
                }
            }
            RunEvent::AssistantTextDelta { item_id, delta } => {
                self.append_assistant_delta(item_id, delta);
            }
            RunEvent::AssistantMessage { item_id, text } => {
                self.push_entry(TranscriptEntry {
                    id: item_id,
                    content: TranscriptContent::Assistant { text },
                });
            }
            RunEvent::Activity { item_id, activity } => {
                self.push_entry(TranscriptEntry {
                    id: item_id,
                    content: TranscriptContent::Activity(activity),
                });
            }
            RunEvent::Diagnostic(message) => {
                self.status = Some(StatusMessage::error(message));
            }
            RunEvent::ApprovalRequired(request) => {
                self.status = None;
                self.push_entry(TranscriptEntry {
                    id: format!("approval-{}", request.id),
                    content: TranscriptContent::System {
                        text: format!("Approval requested:\n{}", request.description),
                    },
                });
                self.approvals.push_back(request);
            }
            RunEvent::ApprovalResolved { id } => {
                self.approvals.retain(|request| request.id != id);
            }
            RunEvent::Finished(outcome) => {
                self.status = match outcome {
                    RunOutcome::Succeeded => None,
                    RunOutcome::Failed(message) => Some(StatusMessage::error(message)),
                    RunOutcome::Cancelled => Some(StatusMessage::info("Cancelled")),
                };
                self.active_run = None;
                self.approvals.clear();
            }
        }
    }

    fn run_disconnected(&mut self) {
        self.active_run = None;
        self.approvals.clear();
        self.status = Some(StatusMessage::error(
            "Agent disconnected without reporting a result",
        ));
    }

    async fn respond_to_approval(&mut self, id: String, decision: ApprovalDecision) {
        let Some(run) = &self.active_run else {
            return;
        };
        if !self.approvals.iter().any(|approval| approval.id == id) {
            return;
        }
        match run.respond(id.clone(), decision).await {
            Ok(()) => {
                self.approvals.retain(|approval| approval.id != id);
                self.status = Some(StatusMessage::info("Approval response sent"));
            }
            Err(error) => self.status = Some(StatusMessage::error(error.to_string())),
        }
    }

    async fn shutdown(&mut self) {
        if let Some(mut run) = self.active_run.take() {
            run.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while run.next_event().await.is_some() {}
            })
            .await;
        }
    }

    async fn submit_prompt(
        &mut self,
        working_dir: PathBuf,
        prompt: String,
        harness: &impl Harness,
    ) -> bool {
        if self.active_run.is_some() || self.current_thread.is_none() {
            return false;
        }

        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            return false;
        }

        self.approvals.clear();
        self.transcript.push(TranscriptEntry {
            id: format!("local-user-{}", self.transcript.len()),
            content: TranscriptContent::User {
                text: prompt.clone(),
            },
        });
        self.status = Some(StatusMessage::info(format!("Starting {}", harness.id())));
        let thread_id = self
            .current_thread
            .as_ref()
            .expect("checked above")
            .id
            .clone();

        match harness
            .start(RunRequest {
                working_dir,
                thread_id,
                prompt,
            })
            .await
        {
            Ok(run) => self.active_run = Some(run),
            Err(error) => self.status = Some(StatusMessage::error(error.to_string())),
        }
        true
    }
}

impl App {
    pub(crate) async fn next_run_event(&mut self) -> Option<RunEvent> {
        match self.conversation.active_run.as_mut() {
            Some(run) => run.next_event().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn apply_run_update(&mut self, event: Option<RunEvent>) {
        match event {
            Some(event) => self.apply_run_event(event),
            None => self.conversation.run_disconnected(),
        }
    }

    pub(crate) async fn shutdown(&mut self) {
        self.conversation.shutdown().await;
    }

    pub(crate) fn apply_run_event(&mut self, event: RunEvent) {
        self.conversation.apply_run_event(event);
    }

    /// Returns whether the prompt was accepted and appended to the transcript.
    pub(crate) async fn submit_prompt(&mut self, prompt: String, harness: &impl Harness) -> bool {
        let working_dir = self
            .conversation
            .current_thread
            .as_ref()
            .and_then(|thread| thread.working_dir.clone())
            .unwrap_or_else(|| self.working_dir.clone());
        self.conversation
            .submit_prompt(working_dir, prompt, harness)
            .await
    }

    pub(crate) async fn respond_to_approval(&mut self, id: String, decision: ApprovalDecision) {
        self.conversation.respond_to_approval(id, decision).await;
    }

    pub(crate) fn cancel_run(&mut self) -> bool {
        let Some(run) = &self.conversation.active_run else {
            return false;
        };
        run.cancel();
        self.conversation.status = Some(StatusMessage::info("Cancelling run"));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_thread_replaces_state_with_its_saved_messages() {
        let mut screen = Conversation::new();
        screen.open(
            HarnessThread {
                id: "thread-1".to_owned(),
                name: None,
                preview: String::new(),
                working_dir: None,
            },
            vec![ThreadMessage {
                id: "message-1".to_owned(),
                content: ThreadMessageContent::Assistant {
                    text: "Saved answer".to_owned(),
                },
            }],
        );

        assert_eq!(screen.current_thread.as_ref().unwrap().id, "thread-1");
        assert_eq!(screen.transcript[0].id, "message-1");
        assert_eq!(screen.transcript[0].primary_text(), "Saved answer");
        assert!(matches!(
            &screen.transcript[0].content,
            TranscriptContent::Assistant { .. }
        ));
    }
}
