use super::super::threads::models::ModelPickerTarget;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::style::Style;
use ratatui_textarea::{TextArea, WrapMode};
use t2code_app::conversation::TranscriptContent;
use t2code_harness::{ApprovalDecision, Harness};

use super::super::{Screen, Tui};
use super::ConversationView;

impl Tui {
    pub(crate) fn open_conversation(&mut self) {
        self.app.mark_focused_completion_seen();
        self.conversation = ConversationView::default();
        self.screen = Screen::Conversation;
    }

    pub(crate) async fn handle_conversation_event(&mut self, event: Event, harness: &impl Harness) {
        if self.threads.models.is_open() {
            self.threads.models.handle_event(event, &mut self.app);
            return;
        }
        match event {
            Event::Key(key) => self.handle_conversation_key(key, harness).await,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.conversation.scroll_history_lines(3),
                MouseEventKind::ScrollDown => self.conversation.scroll_history_lines(-3),
                _ => self.conversation.selection.get_mut().mouse(mouse),
            },
            Event::Paste(text)
                if self
                    .app
                    .conversation()
                    .focused_session()
                    .expect("thread is open")
                    .approvals
                    .is_empty() =>
            {
                self.conversation.input.get_mut().insert_str(text);
            }
            _ => {}
        }
    }

    async fn handle_conversation_key(&mut self, key: KeyEvent, harness: &impl Harness) {
        if key.code == KeyCode::Esc && self.conversation.selection.borrow().active() {
            self.conversation.selection.get_mut().clear();
            return;
        }
        if key.code == KeyCode::Esc {
            if !self.app.cancel_run() {
                self.show_threads();
            }
            return;
        }

        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.conversation.toggle_activity_details();
            return;
        }

        if key.code == KeyCode::Left
            && key.modifiers.is_empty()
            && self
                .conversation
                .input
                .borrow()
                .lines()
                .iter()
                .all(|line| line.is_empty())
        {
            self.show_threads();
            return;
        }

        if !self
            .app
            .conversation()
            .focused_session()
            .expect("thread is open")
            .approvals
            .is_empty()
        {
            self.handle_approval_key(key).await;
            return;
        }

        let input = self.conversation.input.borrow().lines().join("\n");
        let suggestions = super::commands::suggestions(&input).collect::<Vec<_>>();
        if !suggestions.is_empty() && key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.conversation.command_suggestion_selected = self
                        .conversation
                        .command_suggestion_selected
                        .checked_sub(1)
                        .unwrap_or(suggestions.len() - 1);
                    return;
                }
                KeyCode::Down => {
                    self.conversation.command_suggestion_selected =
                        (self.conversation.command_suggestion_selected + 1) % suggestions.len();
                    return;
                }
                KeyCode::Tab | KeyCode::Enter => {
                    let index = self
                        .conversation
                        .command_suggestion_selected
                        .min(suggestions.len() - 1);
                    self.conversation
                        .set_input_text(suggestions[index].0.name());
                    self.conversation.command_suggestion_selected = 0;
                    return;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Tab && key.modifiers.is_empty() {
            if let Some(completed) = super::commands::complete(&input) {
                self.conversation.set_input_text(completed);
                return;
            }
        }

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.input.get_mut().insert_newline();
            } else {
                self.submit_prompt(harness).await;
            }
            return;
        }

        if !self.handle_history_scroll_key(key.code) && !self.handle_prompt_history_key(key) {
            self.conversation.input.get_mut().input(key);
        }
    }

    fn handle_history_scroll_key(&mut self, key: KeyCode) -> bool {
        let lines = match key {
            KeyCode::PageUp => 5,
            KeyCode::PageDown => -5,
            _ => return false,
        };
        self.conversation.scroll_history_lines(lines);
        true
    }

    fn handle_prompt_history_key(&mut self, key: KeyEvent) -> bool {
        if !key.modifiers.is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Up if self.conversation.input.get_mut().cursor().0 == 0 => {
                if self.conversation.prompt_history_index.is_none() {
                    let history = self
                        .app
                        .conversation()
                        .focused_session()
                        .expect("thread is open")
                        .transcript
                        .iter()
                        .filter_map(|entry| match &entry.content {
                            TranscriptContent::User { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if history.is_empty() {
                        return false;
                    }
                    self.conversation.prompt_history = history;
                    self.conversation.prompt_history_draft =
                        Some(self.conversation.input.get_mut().lines().join("\n"));
                    self.conversation.prompt_history_index =
                        Some(self.conversation.prompt_history.len() - 1);
                } else if let Some(index) = self.conversation.prompt_history_index.as_mut() {
                    *index = index.saturating_sub(1);
                }

                if let Some(index) = self.conversation.prompt_history_index {
                    let prompt = self.conversation.prompt_history[index].clone();
                    self.conversation.set_input_text(&prompt);
                }
                true
            }
            KeyCode::Down
                if self.conversation.prompt_history_index.is_some()
                    && self.conversation.input.get_mut().cursor().0 + 1
                        >= self.conversation.input.get_mut().lines().len() =>
            {
                let index = self
                    .conversation
                    .prompt_history_index
                    .expect("history navigation is active");
                if index + 1 < self.conversation.prompt_history.len() {
                    self.conversation.prompt_history_index = Some(index + 1);
                    let prompt = self.conversation.prompt_history[index + 1].clone();
                    self.conversation.set_input_text(&prompt);
                } else {
                    let draft = self
                        .conversation
                        .prompt_history_draft
                        .take()
                        .unwrap_or_default();
                    self.conversation.prompt_history.clear();
                    self.conversation.prompt_history_index = None;
                    self.conversation.set_input_text(&draft);
                }
                true
            }
            _ => false,
        }
    }

    async fn handle_approval_key(&mut self, key: KeyEvent) {
        if self.handle_history_scroll_key(key.code) {
            return;
        }
        let decision = match key.code {
            KeyCode::Char('y' | 'Y') => Some(ApprovalDecision::Allow),
            KeyCode::Char('n' | 'N') => Some(ApprovalDecision::Deny),
            _ => None,
        };
        if let (Some(decision), Some(approval)) = (
            decision,
            self.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .approvals
                .front(),
        ) {
            let id = approval.id.clone();
            self.app.respond_to_approval(id, decision).await;
        }
    }

    async fn submit_prompt(&mut self, harness: &impl Harness) {
        let prompt = self.conversation.input.get_mut().lines().join("\n");
        if let Some(command) = super::commands::parse(&prompt) {
            match command {
                super::commands::Command::Model => {
                    self.threads.models.open(
                        self.app.focused_model_settings(),
                        self.harness_name,
                        ModelPickerTarget::CurrentThread,
                    );
                    self.conversation.clear_prompt();
                }
            }
            return;
        }
        if self.app.submit_prompt(prompt, harness).await {
            self.conversation.invalidate_transcript_cache();
            self.conversation.clear_prompt();
        }
    }
}

impl ConversationView {
    pub(super) fn clear_prompt(&mut self) {
        self.selection.get_mut().clear();
        *self.input.get_mut() = prompt_editor();
        *self.input_area.get_mut() = None;
        self.history_scroll = 0;
        self.prompt_history.clear();
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    pub(super) fn set_input_text(&mut self, text: &str) {
        *self.input.get_mut() = prompt_editor();
        self.input.get_mut().insert_str(text);
    }

    pub(super) fn toggle_activity_details(&mut self) {
        self.full_activity_details = !self.full_activity_details;
    }

    pub(super) fn scroll_history_lines(&mut self, lines: i16) {
        if self.selection.borrow().active() {
            self.selection.get_mut().scroll_lines(lines);
            return;
        }
        if lines > 0 {
            self.history_scroll = self.history_scroll.saturating_add(lines as u16);
        } else {
            self.history_scroll = self.history_scroll.saturating_sub(lines.unsigned_abs());
        }
    }
}

pub(super) fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::WordOrGlyph);
    input.set_cursor_line_style(Style::default());
    input.set_block(ratatui::widgets::Block::default());
    input
}
