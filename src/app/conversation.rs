use std::{collections::VecDeque, path::PathBuf};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::style::Style;
use ratatui_textarea::TextArea;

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

pub(crate) struct ConversationScreen {
    pub(crate) current_thread: Option<HarnessThread>,
    pub(crate) transcript: Vec<TranscriptEntry>,
    pub(crate) input: TextArea<'static>,
    pub(crate) active_run: Option<RunHandle>,
    pub(crate) status: Option<StatusMessage>,
    pub(crate) history_scroll: u16,
    pub(crate) full_activity_details: bool,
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
            full_activity_details: false,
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
        self.input = prompt_editor();
        self.history_scroll = 0;
        self.full_activity_details = false;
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
        self.history_scroll = 0;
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
        self.history_scroll = 0;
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

    fn scroll_history(&mut self, key: KeyCode) -> bool {
        let lines = match key {
            KeyCode::PageUp => 5,
            KeyCode::PageDown => -5,
            _ => return false,
        };
        self.scroll_history_lines(lines);
        true
    }

    fn scroll_history_mouse(&mut self, kind: MouseEventKind) -> bool {
        let lines = match kind {
            MouseEventKind::ScrollUp => 3,
            MouseEventKind::ScrollDown => -3,
            _ => return false,
        };
        self.scroll_history_lines(lines);
        true
    }

    fn scroll_history_lines(&mut self, lines: i16) {
        if lines > 0 {
            self.history_scroll = self.history_scroll.saturating_add(lines as u16);
        } else {
            self.history_scroll = self.history_scroll.saturating_sub(lines.unsigned_abs());
        }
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
                    self.status = Some(StatusMessage::info("Approval response sent"));
                }
                Err(error) => self.status = Some(StatusMessage::error(error.to_string())),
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
            content: TranscriptContent::User {
                text: prompt.clone(),
            },
        });
        self.input = prompt_editor();
        self.history_scroll = 0;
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
    }
}

impl App {
    pub(super) async fn handle_conversation_event(&mut self, event: Event, harness: &impl Harness) {
        match event {
            Event::Key(key) => self.handle_conversation_key(key, harness).await,
            Event::Mouse(mouse) => {
                self.conversation.scroll_history_mouse(mouse.kind);
            }
            Event::Paste(text) => self.conversation.paste(text),
            _ => {}
        }
    }

    async fn handle_conversation_key(&mut self, key: KeyEvent, harness: &impl Harness) {
        if key.code == KeyCode::Esc {
            if let Some(run) = &self.conversation.active_run {
                run.cancel();
                self.conversation.status = Some(StatusMessage::info("Cancelling run"));
            } else {
                self.show_threads(harness).await;
            }
            return;
        }

        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.conversation.full_activity_details = !self.conversation.full_activity_details;
            return;
        }

        if !self.conversation.approvals.is_empty() {
            self.conversation.handle_approval_key(key).await;
            return;
        }

        if key.code == KeyCode::Left
            && key.modifiers.is_empty()
            && self
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty())
        {
            self.show_threads(harness).await;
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
        let working_dir = self
            .conversation
            .current_thread
            .as_ref()
            .and_then(|thread| thread.working_dir.clone())
            .unwrap_or_else(|| self.working_dir.clone());
        self.conversation.send_prompt(working_dir, harness).await;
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
