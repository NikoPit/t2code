use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use ratatui_textarea::{TextArea, WrapMode};
use t2code_app::conversation::TranscriptContent;
use t2code_harness::{ApprovalDecision, Harness, PromptImage};

use super::super::{Screen, Tui};
use super::ConversationView;

impl Tui {
    pub(crate) fn open_conversation(&mut self) {
        self.app.mark_focused_completion_seen();
        self.conversation = ConversationView::default();
        self.screen = Screen::Conversation;
    }

    pub(crate) async fn handle_conversation_event(&mut self, event: Event, harness: &impl Harness) {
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
                self.conversation.input.insert_str(text);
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

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.input.insert_newline();
            } else {
                self.submit_prompt(harness).await;
            }
            return;
        }

        if !self.handle_history_scroll_key(key.code) && !self.handle_prompt_history_key(key) {
            self.conversation.input.input(key);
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
            KeyCode::Up if self.conversation.input.cursor().0 == 0 => {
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
                        Some(self.conversation.input.lines().join("\n"));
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
                    && self.conversation.input.cursor().0 + 1
                        >= self.conversation.input.lines().len() =>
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
        let prompt = self.conversation.input.lines().join("\n");
        let images = std::mem::take(&mut self.conversation.pending_images);
        if self
            .app
            .submit_prompt(prompt, images.clone(), harness)
            .await
        {
            self.conversation.invalidate_transcript_cache();
            self.conversation.clear_prompt();
        } else {
            self.conversation.pending_images = images;
        }
    }
}

impl ConversationView {
    pub(super) fn clear_prompt(&mut self) {
        self.selection.get_mut().clear();
        self.input = prompt_editor();
        self.pending_images.clear();
        self.pending_image_previews.clear();
        self.history_scroll = 0;
        self.prompt_history.clear();
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    pub(crate) fn paste_image(&mut self) -> bool {
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            return false;
        };
        let Ok(image) = clipboard.get_image() else {
            return false;
        };
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, image.width as u32, image.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let Ok(mut writer) = encoder.write_header() else {
            return false;
        };
        if writer.write_image_data(&image.bytes).is_err() {
            return false;
        }
        drop(writer);
        let preview = image_preview(image.width, image.height, &image.bytes);
        self.pending_images.push(PromptImage {
            mime_type: "image/png".to_owned(),
            data: encoded,
        });
        self.pending_image_previews.push(preview);
        true
    }

    pub(super) fn set_input_text(&mut self, text: &str) {
        self.input = prompt_editor();
        self.input.insert_str(text);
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

fn image_preview(width: usize, height: usize, pixels: &[u8]) -> Vec<Line<'static>> {
    let Some(pixel_count) = width.checked_mul(height) else {
        return Vec::new();
    };
    if width == 0 || height == 0 || pixels.len() < pixel_count.saturating_mul(4) {
        return Vec::new();
    }

    let scale = (18.0 / width as f64).min(24.0 / height as f64).min(1.0);
    let preview_width = (width as f64 * scale).round().max(1.0) as usize;
    let preview_height = (height as f64 * scale).round().max(1.0) as usize;
    let color_at = |x: usize, y: usize| {
        let source_x = x * width / preview_width;
        let source_y = y * height / preview_height;
        let offset = (source_y * width + source_x) * 4;
        Color::Rgb(pixels[offset], pixels[offset + 1], pixels[offset + 2])
    };

    (0..preview_height.div_ceil(2))
        .map(|row| {
            let top_y = row * 2;
            let bottom_y = top_y + 1;
            let spans = (0..preview_width)
                .map(|x| {
                    let top = color_at(x, top_y);
                    let bottom = if bottom_y < preview_height {
                        color_at(x, bottom_y)
                    } else {
                        Color::Reset
                    };
                    Span::styled("▀", Style::default().fg(top).bg(bottom))
                })
                .collect::<Vec<_>>();
            Line::from(spans)
        })
        .collect()
}

pub(super) fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::WordOrGlyph);
    input.set_cursor_line_style(Style::default());
    input.set_block(ratatui::widgets::Block::default());
    input
}
