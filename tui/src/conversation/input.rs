use super::super::threads::models::ModelPickerTarget;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::style::Style;
use ratatui_textarea::{TextArea, WrapMode};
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
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(url) = self.conversation.link_at(mouse.column, mouse.row) {
                        let _ = open::that(url);
                    } else {
                        self.conversation.selection.get_mut().mouse(mouse);
                    }
                }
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

        if key.code == KeyCode::Char('t')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.conversation.expanded_activity_groups =
                !self.conversation.expanded_activity_groups;
            self.conversation.invalidate_transcript_cache();
            return;
        }

        if key.code == KeyCode::Char('t')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.conversation.full_activity_details = !self.conversation.full_activity_details;
            self.conversation.invalidate_transcript_cache();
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

        if !self.handle_history_scroll_key(key.code)
            && !self.handle_vertical_history_scroll_key(key.code)
        {
            self.conversation.input.get_mut().input(key);
        }
    }

    fn handle_vertical_history_scroll_key(&mut self, key: KeyCode) -> bool {
        if self
            .conversation
            .input
            .get_mut()
            .lines()
            .iter()
            .any(|line| !line.is_empty())
        {
            return false;
        }
        let lines = match key {
            KeyCode::Up => 1,
            KeyCode::Down => -1,
            _ => return false,
        };
        self.conversation.scroll_history_lines(lines);
        true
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
    }

    pub(super) fn set_input_text(&mut self, text: &str) {
        *self.input.get_mut() = prompt_editor();
        self.input.get_mut().insert_str(text);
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
