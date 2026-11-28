use std::{collections::VecDeque, path::PathBuf};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use tui_textarea::TextArea;

use super::App;
use crate::harness::{
    ApprovalDecision, ApprovalRequest, Harness, HarnessThread, RunEvent, RunHandle, RunOutcome,
    RunRequest, ThreadMessage, ThreadMessageRole,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    User,
    Assistant,
    Tool,
    System,
}

#[derive(Debug, Clone)]
pub(crate) struct TranscriptEntry {
    pub(crate) id: String,
    pub(crate) kind: EntryKind,
    pub(crate) text: String,
}

pub(crate) struct ConversationScreen {
    pub(crate) current_thread: Option<HarnessThread>,
    pub(crate) transcript: Vec<TranscriptEntry>,
    pub(crate) input: TextArea<'static>,
    pub(crate) active_run: Option<RunHandle>,
    pub(crate) status: Option<String>,
    pub(crate) history_scroll: u16,
    pub(crate) approvals: VecDeque<ApprovalRequest>,
}

impl ConversationScreen {
    pub(crate) fn new() -> Self {
        Self {
            current_thread: None,
            transcript: Vec::new(),
            input: prompt_editor(),
            active_run: None,
            status: None,
            history_scroll: 0,
            approvals: VecDeque::new(),
        }
    }

    pub(crate) fn open(&mut self, thread: HarnessThread, messages: Vec<ThreadMessage>) {
        self.current_thread = Some(thread);
        self.transcript = messages
            .into_iter()
            .map(|message| TranscriptEntry {
                id: message.id,
                kind: match message.role {
                    ThreadMessageRole::User => EntryKind::User,
                    ThreadMessageRole::Assistant => EntryKind::Assistant,
                    ThreadMessageRole::Tool => EntryKind::Tool,
                },
                text: message.text,
            })
            .collect();
        self.input = prompt_editor();
        self.history_scroll = 0;
        self.approvals.clear();
        self.status = None;
    }

    fn push_entry(&mut self, id: String, kind: EntryKind, text: String) {
        if let Some(entry) = self.transcript.iter_mut().find(|entry| entry.id == id) {
            entry.text = text;
        } else {
            self.transcript.push(TranscriptEntry { id, kind, text });
        }
        self.history_scroll = 0;
    }

    fn append_assistant_delta(&mut self, item_id: String, delta: String) {
        if let Some(entry) = self.transcript.iter_mut().find(|entry| entry.id == item_id) {
            entry.text.push_str(&delta);
        } else {
            self.transcript.push(TranscriptEntry {
                id: item_id,
                kind: EntryKind::Assistant,
                text: delta,
            });
        }
        self.history_scroll = 0;
    }

    fn apply_run_event(&mut self, event: RunEvent) {
        match event {
            RunEvent::Status(status) => self.status = Some(status),
            RunEvent::ThreadIdChanged(id) => {
                if let Some(thread) = &mut self.current_thread {
                    thread.id = id;
                }
            }
            RunEvent::AssistantTextDelta { item_id, delta } => {
                self.append_assistant_delta(item_id, delta);
            }
            RunEvent::AssistantMessage { item_id, text } => {
                self.push_entry(item_id, EntryKind::Assistant, text);
            }
            RunEvent::ToolActivity {
                item_id,
                description,
                completed,
            } => {
                let text = if completed {
                    format!("Finished: {description}")
                } else {
                    format!("Running: {description}")
                };
                self.push_entry(item_id, EntryKind::Tool, text);
            }
            RunEvent::Diagnostic(message) => {
                self.status = None;
                self.transcript.push(TranscriptEntry {
                    id: format!("diagnostic-{}", self.transcript.len()),
                    kind: EntryKind::System,
                    text: message,
                });
            }
            RunEvent::ApprovalRequired(request) => {
                self.status = None;
                self.push_entry(
                    format!("approval-{}", request.id),
                    EntryKind::System,
                    format!("Approval requested:\n{}", request.description),
                );
                self.approvals.push_back(request);
            }
            RunEvent::ApprovalResolved { id } => {
                self.approvals.retain(|request| request.id != id);
            }
            RunEvent::Finished(outcome) => {
                self.status = None;
                let message = match outcome {
                    RunOutcome::Succeeded => None,
                    RunOutcome::Failed(message) => Some(message),
                    RunOutcome::Cancelled => Some("Cancelled".to_owned()),
                };
                if let Some(message) = message {
                    self.transcript.push(TranscriptEntry {
                        id: "run-error".to_owned(),
                        kind: EntryKind::System,
                        text: message,
                    });
                }
                self.active_run = None;
                self.approvals.clear();
            }
        }
    }

    fn run_disconnected(&mut self) {
        self.active_run = None;
        self.approvals.clear();
        self.status = None;
        self.transcript.push(TranscriptEntry {
            id: "disconnected".to_owned(),
            kind: EntryKind::System,
            text: "Agent disconnected without reporting a result".to_owned(),
        });
    }

    fn scroll_history(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::PageUp => self.history_scroll = self.history_scroll.saturating_add(5),
            KeyCode::PageDown => self.history_scroll = self.history_scroll.saturating_sub(5),
            _ => return false,
        }
        true
    }

    async fn handle_approval_key(&mut self, key: KeyEvent) {
        if self.scroll_history(key.code) {
            return;
        }
        let decision = match key.code {
            KeyCode::Char('y' | 'Y') => Some(ApprovalDecision::Allow),
            KeyCode::Char('n' | 'N') => Some(ApprovalDecision::Deny),
            _ => None,
        };
        if let (Some(decision), Some(run), Some(approval)) =
            (decision, self.active_run.as_ref(), self.approvals.front())
        {
            match run.respond(approval.id.clone(), decision).await {
                Ok(()) => {
                    self.approvals.pop_front();
                    self.status = Some("Approval response sent".to_owned());
                }
                Err(error) => self.transcript.push(TranscriptEntry {
                    id: "approval-error".to_owned(),
                    kind: EntryKind::System,
                    text: error.to_string(),
                }),
            }
        }
    }

    fn paste(&mut self, text: String) {
        if self.approvals.is_empty() {
            self.input.insert_str(text);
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

    async fn send_prompt(&mut self, working_dir: PathBuf, harness: &impl Harness) {
        if self.active_run.is_some() || self.current_thread.is_none() {
            return;
        }

        let prompt = self.input.lines().join("\n").trim().to_owned();
        if prompt.is_empty() {
            return;
        }

        self.approvals.clear();
        self.transcript.push(TranscriptEntry {
            id: format!("local-user-{}", self.transcript.len()),
            kind: EntryKind::User,
            text: prompt.clone(),
        });
        self.input = prompt_editor();
        self.history_scroll = 0;
        self.status = Some(format!("Starting {}", harness.id()));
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
            Err(error) => {
                self.status = None;
                self.transcript.push(TranscriptEntry {
                    id: format!("error-{}", self.transcript.len()),
                    kind: EntryKind::System,
                    text: error.to_string(),
                });
            }
        }
    }
}

impl App {
    pub(super) async fn handle_conversation_event(&mut self, event: Event, harness: &impl Harness) {
        match event {
            Event::Key(key) => self.handle_conversation_key(key, harness).await,
            Event::Paste(text) => self.conversation.paste(text),
            _ => {}
        }
    }

    async fn handle_conversation_key(&mut self, key: KeyEvent, harness: &impl Harness) {
        if key.code == KeyCode::Esc {
            if let Some(run) = &self.conversation.active_run {
                run.cancel();
                self.conversation.status = Some("Cancelling run".to_owned());
            } else {
                self.show_threads(harness).await;
            }
            return;
        }

        if !self.conversation.approvals.is_empty() {
            self.conversation.handle_approval_key(key).await;
            return;
        }

        if let Some(action) = prompt_action(key) {
            match action {
                PromptAction::Newline => self.conversation.input.insert_newline(),
                PromptAction::Submit => self.send_prompt(harness).await,
            }
            return;
        }

        if !self.conversation.scroll_history(key.code) {
            self.conversation.input.input(key);
        }
    }

    pub(super) async fn next_run_event(&mut self) -> Option<RunEvent> {
        match self.conversation.active_run.as_mut() {
            Some(run) => run.next_event().await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn apply_run_update(&mut self, event: Option<RunEvent>) {
        match event {
            Some(event) => self.apply_run_event(event),
            None => self.conversation.run_disconnected(),
        }
    }

    pub(super) async fn shutdown(&mut self) {
        self.conversation.shutdown().await;
    }

    pub(super) fn apply_run_event(&mut self, event: RunEvent) {
        self.conversation.apply_run_event(event);
    }

    pub(super) async fn send_prompt(&mut self, harness: &impl Harness) {
        self.conversation
            .send_prompt(self.working_dir.clone(), harness)
            .await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptAction {
    Submit,
    Newline,
}

fn prompt_action(key: KeyEvent) -> Option<PromptAction> {
    if key.code != KeyCode::Enter {
        return None;
    }
    Some(if key.modifiers.contains(KeyModifiers::SHIFT) {
        PromptAction::Newline
    } else {
        PromptAction::Submit
    })
}

pub(crate) fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_cursor_line_style(Style::default());
    input.set_placeholder_text("Ask Codex to do anything");
    input.set_block(ratatui::widgets::Block::default());
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_thread_replaces_state_with_its_saved_messages() {
        let mut screen = ConversationScreen::new();
        screen.open(
            HarnessThread {
                id: "thread-1".to_owned(),
                name: None,
                preview: String::new(),
            },
            vec![ThreadMessage {
                id: "message-1".to_owned(),
                role: ThreadMessageRole::Assistant,
                text: "Saved answer".to_owned(),
            }],
        );

        assert_eq!(screen.current_thread.as_ref().unwrap().id, "thread-1");
        assert_eq!(screen.transcript[0].text, "Saved answer");
        assert_eq!(screen.transcript[0].kind, EntryKind::Assistant);
    }
}
