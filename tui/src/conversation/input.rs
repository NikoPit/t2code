use super::super::threads::models::ModelPickerTarget;
use clipboard_rs::{Clipboard, ClipboardContext, common::RustImage};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use image::ImageEncoder;
use ratatui::layout::Size;
use ratatui::style::Style;
use ratatui_image::{Resize, picker::Picker, protocol::Protocol};
use ratatui_textarea::{TextArea, WrapMode};
use t2code_app::conversation::TranscriptContent;
use t2code_harness::{ApprovalDecision, HarnessSet, PromptImage};

use super::super::{Screen, Tui};
use super::{ConversationView, PendingImage};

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

    pub(crate) async fn handle_conversation_event(
        &mut self,
        event: Event,
        harnesses: &(impl HarnessSet + ?Sized),
    ) {
        if self.threads.models.is_open() {
            self.threads.models.handle_event(event, &mut self.app);
            if let Some(error) = self.threads.models.take_save_error() {
                self.toasts.error(error);
            }
            return;
        }
        match event {
            Event::Key(key) => self.handle_conversation_key(key, harnesses).await,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.conversation.scroll_history_lines(3),
                MouseEventKind::ScrollDown => self.conversation.scroll_history_lines(-3),
                MouseEventKind::Moved => {
                    self.conversation
                        .set_hover_position(Some((mouse.column, mouse.row)));
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if self
                        .conversation
                        .remove_pending_image_at(mouse.column, mouse.row)
                    {
                        return;
                    }
                    match self.conversation.link_at(mouse.column, mouse.row) {
                        Some(url) => {
                            if let Err(error) = open::that(&url) {
                                self.toasts.error(format!("Could not open link: {error}"));
                            }
                        }
                        None => self.conversation.selection.mouse(mouse),
                    }
                }
                _ => self.conversation.selection.mouse(mouse),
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
                    self.paste_image(true);
                } else {
                    self.conversation.reset_prompt_history_navigation();
                    self.conversation.input.insert_str(text);
                    self.paste_image(false);
                }
            }
            _ => {}
        }
    }

    async fn handle_conversation_key(
        &mut self,
        key: KeyEvent,
        harnesses: &(impl HarnessSet + ?Sized),
    ) {
        if key.code == KeyCode::Esc && self.conversation.selection.active() {
            self.conversation.selection.clear();
            return;
        }
        if key.code == KeyCode::Esc {
            if !self.app.cancel_run() && !self.toasts.clear() {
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

        let input = self.conversation.input.lines().join("\n");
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
                    self.conversation.reset_prompt_history_navigation();
                    self.conversation.command_suggestion_selected = 0;
                    return;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Tab && key.modifiers.is_empty() {
            if let Some(completed) = super::commands::complete(&input) {
                self.conversation.reset_prompt_history_navigation();
                self.conversation.set_input_text(completed);
                return;
            }
        }

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.reset_prompt_history_navigation();
                self.conversation.input.insert_newline();
            } else {
                self.conversation.reset_prompt_history_navigation();
                self.submit_prompt(harnesses).await;
            }
            return;
        }

        if key.code == KeyCode::Backspace
            && self
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty())
            && self.conversation.remove_last_pending_image()
        {
            return;
        }

        if is_image_paste_key(key.code, key.modifiers) {
            self.conversation.reset_prompt_history_navigation();
            self.paste_image(true);
            return;
        }

        if self.conversation.handle_prompt_history_key(key) {
            return;
        }

        if !self.handle_history_scroll_key(key.code)
            && !self.handle_vertical_history_scroll_key(key.code)
        {
            if matches!(
                key.code,
                KeyCode::Backspace | KeyCode::Delete | KeyCode::Enter | KeyCode::Char(_)
            ) {
                self.conversation.reset_prompt_history_navigation();
            }
            self.conversation.input.input(key);
        }
    }

    fn handle_vertical_history_scroll_key(&mut self, key: KeyCode) -> bool {
        if self
            .conversation
            .input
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

    fn paste_image(&mut self, report_error: bool) {
        match load_clipboard_image(self.image_picker.clone()) {
            Ok((image, preview)) => self.conversation.add_pasted_image(image, preview),
            Err(error) if report_error => self.toasts.error(format!("Image paste failed: {error}")),
            Err(_) => {}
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
            if let Err(error) = self.app.respond_to_approval(id, decision).await {
                self.toasts.error(error.to_string());
            }
        }
    }

    async fn submit_prompt(&mut self, harnesses: &(impl HarnessSet + ?Sized)) {
        let prompt = self.conversation.input.lines().join("\n");
        if let Some(command) = super::commands::parse(&prompt) {
            match command {
                super::commands::Command::Model => {
                    let current_thread = self
                        .app
                        .conversation()
                        .focused_session()
                        .and_then(|session| session.current_thread.as_ref());
                    let harness_id = current_thread
                        .map(|thread| thread.harness_id.clone())
                        .filter(|id| !id.is_empty())
                        .unwrap_or_else(|| self.default_harness_id());
                    let current_model = current_thread
                        .map(|thread| thread.model.clone())
                        .filter(|model| !model.is_empty() && model != "unknown");
                    self.threads.models.open(
                        Some(&harness_id),
                        self.app.focused_model_settings(),
                        ModelPickerTarget::CurrentThread {
                            harness_id: harness_id.clone(),
                            current_model,
                        },
                    );
                    self.conversation.record_prompt_history(&prompt);
                    self.conversation.clear_prompt();
                }
            }
            return;
        }
        let pending_images = std::mem::take(&mut self.conversation.pending_images);
        let images = pending_images
            .iter()
            .map(|item| item.image.clone())
            .collect::<Vec<_>>();
        let session_id = self
            .app
            .conversation()
            .focused_id()
            .expect("thread is open");
        let history_prompt = prompt.clone();
        match self.app.submit_prompt(prompt, images, harnesses).await {
            Ok(submission) => {
                let record_history = submission.entry_id().is_some();
                if let Some(image_entry_id) = submission.into_entry_id() {
                    if record_history {
                        self.conversation.record_prompt_history(&history_prompt);
                    }
                    let previews = pending_images
                        .into_iter()
                        .filter_map(|item| item.preview)
                        .collect::<Vec<_>>();
                    if !previews.is_empty() {
                        self.conversation
                            .sent_image_previews
                            .entry(session_id)
                            .or_default()
                            .insert(image_entry_id, previews);
                    }
                    self.conversation.invalidate_transcript_cache();
                    self.conversation.clear_prompt();
                } else {
                    self.conversation.pending_images = pending_images;
                }
            }
            Err(error) => {
                self.conversation.pending_images = pending_images;
                self.toasts.error(format!("{error:#}"));
            }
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
        self.selection.clear();
        self.input = prompt_editor();
        self.input_area = None;
        self.pending_images.clear();
        self.history_scroll = 0;
        self.reset_prompt_history_navigation();
    }

    pub(crate) fn add_pasted_image(&mut self, image: PromptImage, preview: Option<Protocol>) {
        self.pending_images.push(PendingImage {
            image,
            preview,
            area: None,
        });
    }

    fn remove_pending_image(&mut self, image_index: usize) -> bool {
        if image_index >= self.pending_images.len() {
            return false;
        }
        self.pending_images.remove(image_index);
        for item in &mut self.pending_images {
            item.area = None;
        }
        true
    }

    pub(super) fn remove_last_pending_image(&mut self) -> bool {
        self.pending_images
            .len()
            .checked_sub(1)
            .is_some_and(|index| self.remove_pending_image(index))
    }

    pub(super) fn remove_pending_image_at(&mut self, x: u16, y: u16) -> bool {
        let image_index = self.pending_images.iter().position(|item| {
            item.area
                .is_some_and(|area| area.contains(ratatui::layout::Position { x, y }))
        });
        image_index.is_some_and(|index| self.remove_pending_image(index))
    }

    pub(super) fn set_input_text(&mut self, text: &str) {
        self.input = prompt_editor();
        self.input.insert_str(text);
    }

    pub(super) fn record_prompt_history(&mut self, prompt: &str) {
        if !prompt.trim().is_empty() {
            self.prompt_history.push(prompt.to_owned());
        }
    }

    pub(super) fn reset_prompt_history_navigation(&mut self) {
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    fn handle_prompt_history_key(&mut self, key: KeyEvent) -> bool {
        if !key.modifiers.is_empty() || !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            return false;
        }

        let lines = self.input.lines();
        let input_is_empty = lines.iter().all(String::is_empty);
        let single_line_draft = lines.len() == 1 && self.input.cursor().0 == 0;
        if self.prompt_history_index.is_none() && !input_is_empty && !single_line_draft {
            return false;
        }

        if self.prompt_history.is_empty() {
            return false;
        }

        match key.code {
            KeyCode::Up => {
                let index = match self.prompt_history_index {
                    Some(index) => index.saturating_sub(1),
                    None => {
                        self.prompt_history_draft = Some(self.input.lines().join("\n"));
                        self.prompt_history.len() - 1
                    }
                };
                self.prompt_history_index = Some(index);
                let prompt = self.prompt_history[index].clone();
                self.set_input_text(&prompt);
            }
            KeyCode::Down => {
                let Some(index) = self.prompt_history_index else {
                    return false;
                };
                if index + 1 < self.prompt_history.len() {
                    let next_index = index + 1;
                    self.prompt_history_index = Some(next_index);
                    let prompt = self.prompt_history[next_index].clone();
                    self.set_input_text(&prompt);
                } else {
                    let draft = self.prompt_history_draft.take().unwrap_or_default();
                    self.prompt_history_index = None;
                    self.set_input_text(&draft);
                }
            }
            _ => unreachable!(),
        }
        true
    }

    pub(super) fn scroll_history_lines(&mut self, lines: i16) {
        if self.selection.active() {
            self.selection.scroll_lines(lines);
            return;
        }
        self.history_scroll = self
            .history_scroll
            .saturating_add_signed(isize::from(lines));
    }
}

pub(super) fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::WordOrGlyph);
    input.set_cursor_line_style(Style::default());
    input.set_block(ratatui::widgets::Block::default());
    input
}
