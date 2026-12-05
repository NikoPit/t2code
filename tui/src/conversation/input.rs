use clipboard_rs::{Clipboard, ClipboardContext, common::RustImage};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use image::ImageEncoder;
use ratatui::layout::Size;
use ratatui::style::Style;
use ratatui_image::{Resize, picker::Picker, protocol::Protocol};
use ratatui_textarea::{TextArea, WrapMode};
use t2code_app::conversation::TranscriptContent;
use t2code_harness::{ApprovalDecision, Harness, PromptImage};

use super::super::{Screen, Tui};
use super::ConversationView;

pub(super) fn load_clipboard_image(
    picker: Option<Picker>,
) -> std::result::Result<(PromptImage, Option<Protocol>), String> {
    let clipboard_rs_error = match ClipboardContext::new() {
        Ok(clipboard) => match clipboard.get_image() {
            Ok(image) => match image.to_rgba8() {
                Ok(rgba) => {
                    if let Some(image) = prepare_image(rgba, picker.as_ref()) {
                        return Ok(image);
                    }
                    "clipboard-rs could not prepare the image".to_owned()
                }
                Err(error) => format!("clipboard-rs could not decode the image: {error}"),
            },
            Err(error) => format!("clipboard-rs found no image: {error}"),
        },
        Err(error) => format!("clipboard-rs could not open the clipboard: {error}"),
    };

    let arboard_result = (|| {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        let image = clipboard.get_image().map_err(|error| error.to_string())?;
        let width = u32::try_from(image.width).map_err(|error| error.to_string())?;
        let height = u32::try_from(image.height).map_err(|error| error.to_string())?;
        let rgba = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
            .ok_or_else(|| "invalid RGBA image data".to_owned())?;
        prepare_image(rgba, picker.as_ref()).ok_or_else(|| "could not prepare image".to_owned())
    })();

    arboard_result.map_err(|arboard_error| {
        format!("{clipboard_rs_error}. arboard fallback failed: {arboard_error}")
    })
}

fn prepare_image(
    rgba: image::RgbaImage,
    picker: Option<&Picker>,
) -> Option<(PromptImage, Option<Protocol>)> {
    let (width, height) = (rgba.width(), rgba.height());
    let mut encoded = Vec::new();
    image::codecs::png::PngEncoder::new(&mut encoded)
        .write_image(&rgba, width, height, image::ExtendedColorType::Rgba8)
        .ok()?;
    let preview = picker.and_then(|picker| {
        picker
            .new_protocol(
                image::DynamicImage::ImageRgba8(rgba),
                Size::new(18, 6),
                Resize::Fit(None),
            )
            .ok()
    });
    Some((
        PromptImage {
            mime_type: "image/png".to_owned(),
            data: encoded.into(),
        },
        preview,
    ))
}

impl Tui {
    pub(crate) fn open_conversation(&mut self) {
        self.app.mark_focused_completion_seen();
        let sent_image_previews = std::mem::take(&mut self.conversation.sent_image_previews);
        self.conversation = ConversationView::default();
        self.conversation.sent_image_previews = sent_image_previews;
        let session_id = self
            .app
            .conversation()
            .focused_id()
            .expect("thread is open");
        let transcript_images = self
            .app
            .conversation()
            .focused_session()
            .expect("thread is open")
            .transcript
            .iter()
            .filter_map(|entry| match &entry.content {
                TranscriptContent::User { images, .. } if !images.is_empty() => {
                    Some((entry.id.clone(), images.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if let Some(picker) = &self.image_picker {
            let previews = self
                .conversation
                .sent_image_previews
                .entry(session_id)
                .or_default();
            for (entry_id, images) in transcript_images {
                if previews.contains_key(&entry_id) {
                    continue;
                }
                let protocols = images
                    .iter()
                    .filter_map(|image| {
                        let decoded = image::load_from_memory(&image.data).ok()?;
                        picker
                            .new_protocol(decoded, Size::new(18, 6), Resize::Fit(None))
                            .ok()
                    })
                    .collect::<Vec<_>>();
                if !protocols.is_empty() {
                    previews.insert(entry_id, protocols);
                }
            }
        }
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
                if text.is_empty() {
                    self.start_image_paste(true);
                } else {
                    self.conversation.input.insert_str(text);
                    self.start_image_paste(false);
                }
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

        if is_image_paste_key(key.code, key.modifiers) {
            self.start_image_paste(true);
            return;
        }

        if !self.handle_history_scroll_key(key.code) && !self.handle_prompt_history_key(key) {
            self.conversation.input.input(key);
        }
    }

    fn start_image_paste(&mut self, report_error: bool) {
        if self.image_paste_task.is_some() {
            return;
        }
        self.conversation.image_paste_error = None;
        self.image_paste_report_error = report_error;
        self.image_paste_task = Some(tokio::task::spawn_blocking({
            let picker = self.image_picker.clone();
            move || load_clipboard_image(picker)
        }));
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
                            TranscriptContent::User { text, .. } => Some(text.clone()),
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
        let session = self
            .app
            .conversation()
            .focused_session()
            .expect("thread is open");
        let session_id = self
            .app
            .conversation()
            .focused_id()
            .expect("thread is open");
        let is_follow_up = session.active_run.is_some();
        let transcript_len = session.transcript.len();
        if self
            .app
            .submit_prompt(prompt, images.clone(), harness)
            .await
        {
            let image_entry_id = if is_follow_up {
                self.app
                    .conversation()
                    .focused_session()
                    .and_then(|session| session.pending_follow_ups.last())
                    .map(|follow_up| format!("accepted-{}", follow_up.id))
            } else {
                Some(format!("local-user-{transcript_len}"))
            };
            if let Some(image_entry_id) = image_entry_id
                && !self.conversation.pending_image_previews.is_empty()
            {
                self.conversation
                    .sent_image_previews
                    .entry(session_id)
                    .or_default()
                    .insert(
                        image_entry_id,
                        std::mem::take(&mut self.conversation.pending_image_previews),
                    );
            }
            self.conversation.invalidate_transcript_cache();
            self.conversation.clear_prompt();
        } else {
            self.conversation.pending_images = images;
        }
    }
}

pub(super) fn is_image_paste_key(code: KeyCode, modifiers: KeyModifiers) -> bool {
    if !matches!(code, KeyCode::Char('v' | 'V')) {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        modifiers.contains(KeyModifiers::SUPER) || modifiers.contains(KeyModifiers::CONTROL)
    }
    #[cfg(not(target_os = "macos"))]
    {
        modifiers == KeyModifiers::CONTROL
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

    pub(crate) fn add_pasted_image(&mut self, image: PromptImage, preview: Option<Protocol>) {
        if let Some(preview) = preview {
            self.pending_image_previews.push(preview);
        }
        self.pending_images.push(image);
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

pub(super) fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::WordOrGlyph);
    input.set_cursor_line_style(Style::default());
    input.set_block(ratatui::widgets::Block::default());
    input
}
