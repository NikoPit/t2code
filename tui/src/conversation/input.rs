use super::super::threads::models::ModelPickerTarget;
use clipboard_rs::{Clipboard, ClipboardContext, common::RustImage};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use image::ImageEncoder;
use ratatui::layout::Size;
use ratatui::style::Style;
use ratatui_image::{Resize, picker::Picker, protocol::Protocol};
use ratatui_textarea::{TextArea, WrapMode};
use t2code_app::conversation::TranscriptContent;
use t2code_harness::{
    ApprovalDecision, ElicitationAction, ElicitationRequest, HarnessSet, PromptImage,
};

use super::super::{
    Screen, Tui,
    effects::Effect,
    is_copy_key,
    overlay::{Outcome, Overlay, OverlayContext},
    toast::Toast,
};
use super::{ConversationView, ElicitationCommand, PendingImage};

pub(crate) type ClipboardImageLoader =
    fn(Option<Picker>) -> std::result::Result<(PromptImage, Option<Protocol>), String>;

pub(crate) fn load_clipboard_image(
    picker: Option<Picker>,
) -> std::result::Result<(PromptImage, Option<Protocol>), String> {
    let arboard_error = match (|| {
        let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
        let image = clipboard.get_image().map_err(|error| error.to_string())?;
        let width = u32::try_from(image.width).map_err(|error| error.to_string())?;
        let height = u32::try_from(image.height).map_err(|error| error.to_string())?;
        let rgba = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
            .ok_or_else(|| "invalid RGBA image data".to_owned())?;
        prepare_image(rgba, picker.as_ref()).ok_or_else(|| "could not prepare image".to_owned())
    })() {
        Ok(image) => return Ok(image),
        Err(error) => error,
    };

    let clipboard_rs_result = (|| {
        let clipboard = ClipboardContext::new().map_err(|error| error.to_string())?;
        let image = clipboard.get_image().map_err(|error| error.to_string())?;
        let rgba = image.to_rgba8().map_err(|error| error.to_string())?;
        prepare_image(rgba, picker.as_ref()).ok_or_else(|| "could not prepare image".to_owned())
    })();

    clipboard_rs_result.map_err(|clipboard_rs_error| {
        format!(
            "arboard failed: {arboard_error}. clipboard-rs fallback failed: {clipboard_rs_error}"
        )
    })
}

pub(super) fn prepare_image(
    rgba: image::RgbaImage,
    picker: Option<&Picker>,
) -> Option<(PromptImage, Option<Protocol>)> {
    let (width, height) = (rgba.width(), rgba.height());
    let mut encoded = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(
        &mut encoded,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Sub,
    )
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

pub(crate) fn image_preview(picker: &Picker, image: &PromptImage) -> Option<Protocol> {
    let decoded = image::load_from_memory(&image.data).ok()?;
    picker
        .new_protocol(decoded, Size::new(18, 6), Resize::Fit(None))
        .ok()
}

impl Tui {
    pub(crate) fn open_conversation(&mut self) {
        self.app.mark_focused_completion_seen();
        self.report_unread_store_error();
        let sent_image_previews = std::mem::take(&mut self.conversation.sent_image_previews);
        self.conversation = ConversationView::default();
        self.conversation.sent_image_previews = sent_image_previews;
        self.load_current_draft();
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
                    .filter_map(|image| image_preview(picker, image))
                    .collect::<Vec<_>>();
                if !protocols.is_empty() {
                    previews.insert(entry_id, protocols);
                }
            }
        }
        self.screen = Screen::Conversation;
    }

    /// Applies `event` to the conversation and returns the effects the loop has to perform.
    pub(crate) fn handle_conversation_event(&mut self, event: Event) -> Vec<Effect> {
        match event {
            Event::Key(key) => self.handle_conversation_key(key),
            Event::Mouse(mouse) => {
                match mouse.kind {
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
                            return Vec::new();
                        }
                        match self.conversation.link_at(mouse.column, mouse.row) {
                            Some(url) => {
                                return vec![Effect::OpenUrl {
                                    url,
                                    elicitation: None,
                                }];
                            }
                            None => self.conversation.selection.mouse(mouse),
                        }
                    }
                    _ => self.conversation.selection.mouse(mouse),
                }
                Vec::new()
            }
            Event::Paste(text) => {
                if text.is_empty() {
                    return self.paste_image();
                }
                self.conversation.reset_prompt_history_navigation();
                self.conversation.input.insert_str(text);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_conversation_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.code == KeyCode::Esc && self.conversation.selection.active() {
            self.conversation.selection.clear();
            return Vec::new();
        }
        if key.code == KeyCode::Esc {
            if !self.app.cancel_run() && !self.toasts.clear() {
                return self.show_threads();
            }
            return Vec::new();
        }

        if key.code == KeyCode::Char('t')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.conversation.expanded_activity_groups =
                !self.conversation.expanded_activity_groups;
            self.conversation.invalidate_transcript_cache();
            return Vec::new();
        }

        if key.code == KeyCode::Char('t')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.conversation.full_activity_details = !self.conversation.full_activity_details;
            self.conversation.invalidate_transcript_cache();
            return Vec::new();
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
            return self.show_threads();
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
                    return Vec::new();
                }
                KeyCode::Down => {
                    self.conversation.command_suggestion_selected =
                        (self.conversation.command_suggestion_selected + 1) % suggestions.len();
                    return Vec::new();
                }
                KeyCode::Tab | KeyCode::Enter => {
                    let index = self
                        .conversation
                        .command_suggestion_selected
                        .min(suggestions.len() - 1);
                    self.conversation.reset_prompt_history_navigation();
                    self.conversation
                        .set_input_text(suggestions[index].0.name());
                    self.conversation.command_suggestion_selected = 0;
                    return Vec::new();
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Tab
            && key.modifiers.is_empty()
            && let Some(completed) = super::commands::complete(&input)
        {
            self.conversation.reset_prompt_history_navigation();
            self.conversation.set_input_text(completed);
            return Vec::new();
        }

        if key.code == KeyCode::Enter {
            self.conversation.reset_prompt_history_navigation();
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.input.insert_newline();
                return Vec::new();
            }
            return vec![Effect::SubmitPrompt];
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
            return Vec::new();
        }

        if is_image_paste_key(key.code, key.modifiers) {
            return self.paste_image();
        }

        if !self.handle_prompt_history_key(key)
            && !self.handle_history_scroll_key(key.code)
            && !self.handle_vertical_history_scroll_key(key.code)
            && self.conversation.input.input(key)
        {
            self.conversation.reset_prompt_history_navigation();
        }
        Vec::new()
    }

    fn handle_prompt_history_key(&mut self, key: KeyEvent) -> bool {
        if !key.modifiers.is_empty() {
            return false;
        }
        let view = &mut self.conversation;
        let row = view.input.cursor().0;
        let index = match key.code {
            KeyCode::Up if row == 0 => match view.prompt_history_index {
                Some(index) => index.saturating_sub(1),
                None => {
                    view.prompt_history = self
                        .app
                        .conversation()
                        .focused_session()
                        .expect("thread is open")
                        .transcript
                        .iter()
                        .filter_map(|entry| match &entry.content {
                            TranscriptContent::User { text, .. } if !text.is_empty() => {
                                Some(text.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    let Some(index) = view.prompt_history.len().checked_sub(1) else {
                        return false;
                    };
                    view.prompt_history_draft = Some(view.input.lines().join("\n"));
                    index
                }
            },
            KeyCode::Down if row + 1 == view.input.lines().len() => {
                let Some(index) = view.prompt_history_index else {
                    return false;
                };
                if index + 1 == view.prompt_history.len() {
                    let draft = view.prompt_history_draft.take().unwrap_or_default();
                    view.reset_prompt_history_navigation();
                    view.set_input_text(&draft);
                    return true;
                }
                index + 1
            }
            _ => return false,
        };
        view.prompt_history_index = Some(index);
        let prompt = view.prompt_history[index].clone();
        view.set_input_text(&prompt);
        true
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

    /// Adds the image on the clipboard, or returns a toast when there is none.
    fn paste_image(&mut self) -> Vec<Effect> {
        match (self.clipboard_image_loader)(self.image_picker.clone()) {
            Ok((image, preview)) => {
                self.conversation.add_pasted_image(image, preview);
                Vec::new()
            }
            Err(error) => vec![Effect::Toast(Toast::error(format!(
                "Image paste failed: {error}"
            )))],
        }
    }

    /// Opens `url`, reporting the outcome to `elicitation`'s prompt or as an error toast.
    pub(crate) fn open_url(&mut self, url: &str, elicitation: Option<&ElicitationRequest>) {
        let result = open::that(url).map_err(|error| error.to_string());
        match elicitation {
            Some(request) => {
                if let Some(state) = self.conversation.sync_elicitation(Some(request)) {
                    state.mark_url_opened(result);
                }
            }
            None => {
                if let Err(error) = result {
                    self.toasts.error(format!("Could not open link: {error}"));
                }
            }
        }
    }

    /// Sends the prompt in the composer and returns the effects its command asks for.
    pub(crate) async fn submit_prompt(
        &mut self,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Vec<Effect> {
        let prompt = self.conversation.input.lines().join("\n");
        let mut effects = Vec::new();
        if let Some(command) = super::commands::parse(&prompt) {
            match command {
                super::commands::Command::Fork => {
                    match self.app.fork_focused_thread(harnesses).await {
                        Ok(()) => self.open_conversation(),
                        Err(error) => {
                            effects.push(Effect::Toast(Toast::error(format!("{error:#}"))));
                        }
                    }
                }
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
                    effects.extend(self.threads.models.open(
                        Some(&harness_id),
                        self.app.focused_model_settings(),
                        ModelPickerTarget::CurrentThread {
                            harness_id: harness_id.clone(),
                            current_model,
                        },
                    ));
                    self.conversation.clear_prompt();
                }
                super::commands::Command::Context => {
                    self.conversation.clear_prompt();
                    self.conversation.context_open = true;
                }
            }
            return effects;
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
        match self.app.submit_prompt(prompt, images, harnesses).await {
            Ok(submission) => {
                if let Some(image_entry_id) = submission.into_entry_id() {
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
                effects.push(Effect::Toast(Toast::error(format!("{error:#}"))));
            }
        }
        effects
    }
}

/// The request an agent is blocked on.
///
/// The conversation layout reserves the composer's rows for this prompt, because its height
/// drives that layout, and draws it there. Being on the stack is what gives it the keys
/// first: answering the request always wins over the composer below it.
pub(crate) struct ApprovalOverlay;

impl Overlay for ApprovalOverlay {
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome {
        match event {
            Event::Key(key) => handle_approval_key(*key, ctx),
            // The composer is blocked while an approval waits.
            Event::Paste(_) => Outcome::Consumed,
            // Mouse clicks and scrolling still act on the transcript.
            _ => Outcome::Ignored,
        }
    }
}

fn handle_approval_key(key: KeyEvent, ctx: &mut OverlayContext<'_>) -> Outcome {
    // Esc cancels the run, Ctrl+T toggles activity detail, a bare Left leaves the
    // conversation and Ctrl+C copies or confirms a quit. Those act on the conversation rather
    // than on the approval, so they keep falling through.
    if key.code == KeyCode::Esc
        || (key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL))
        || (key.code == KeyCode::Left
            && key.modifiers.is_empty()
            && ctx
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty()))
        || is_copy_key(key.code, key.modifiers)
    {
        return Outcome::Ignored;
    }
    if scroll_history(key.code, ctx) {
        return Outcome::Consumed;
    }
    let decision = match key.code {
        KeyCode::Char('y' | 'Y') => Some(ApprovalDecision::Allow),
        KeyCode::Char('n' | 'N') => Some(ApprovalDecision::Deny),
        _ => None,
    };
    if let Some(decision) = decision
        && let Some(approval) = ctx
            .app
            .conversation()
            .focused_session()
            .and_then(|session| session.approvals.front())
    {
        ctx.effects.push(Effect::RespondToApproval {
            id: approval.id.clone(),
            decision,
        });
    }
    Outcome::Consumed
}

/// The form or URL an agent is blocked on.
///
/// Like an approval it is drawn by the conversation layout, which reserves the composer's
/// rows for it, and owns the keys first while it waits.
pub(crate) struct ElicitationOverlay;

impl Overlay for ElicitationOverlay {
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome {
        let Some(request) = ctx
            .app
            .conversation()
            .focused_session()
            .and_then(|session| session.elicitations.front().cloned())
        else {
            return Outcome::Ignored;
        };
        match event {
            Event::Key(key) => {
                // A selection keeps the copy shortcut and Esc clears it, exactly as they do
                // without a prompt.
                if is_copy_key(key.code, key.modifiers)
                    && ctx.conversation.selection.text().is_some()
                {
                    return Outcome::Ignored;
                }
                if key.code == KeyCode::Esc && ctx.conversation.selection.active() {
                    return Outcome::Ignored;
                }
                if scroll_history(key.code, ctx) {
                    return Outcome::Consumed;
                }
                // Ctrl+C dismisses the prompt instead of asking to quit t2code.
                let dismiss = matches!(key.code, KeyCode::Char('c' | 'C'))
                    && key.modifiers == KeyModifiers::CONTROL;
                let command = if dismiss {
                    Some(ElicitationCommand::Respond(ElicitationAction::Cancel))
                } else {
                    ctx.conversation
                        .sync_elicitation(Some(&request))
                        .and_then(|state| state.handle_key(&request, *key))
                };
                match command {
                    Some(ElicitationCommand::Respond(action)) => {
                        ctx.effects.push(Effect::RespondToElicitation {
                            id: request.id,
                            action,
                        });
                    }
                    Some(ElicitationCommand::OpenUrl(url)) => {
                        ctx.effects.push(Effect::OpenUrl {
                            url,
                            elicitation: Some(request),
                        });
                    }
                    None => {}
                }
                Outcome::Consumed
            }
            Event::Paste(text) => {
                if let Some(state) = ctx.conversation.sync_elicitation(Some(&request)) {
                    state.handle_paste(&request, text);
                }
                Outcome::Consumed
            }
            // Mouse clicks and scrolling still act on the transcript.
            _ => Outcome::Ignored,
        }
    }
}

/// Scrolls the transcript for a page key and reports whether the key was one.
fn scroll_history(code: KeyCode, ctx: &mut OverlayContext<'_>) -> bool {
    let lines = match code {
        KeyCode::PageUp => 5,
        KeyCode::PageDown => -5,
        _ => return false,
    };
    ctx.conversation.scroll_history_lines(lines);
    true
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

    fn reset_prompt_history_navigation(&mut self) {
        self.prompt_history.clear();
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_png_and_optional_terminal_preview() {
        let rgba = image::RgbaImage::from_pixel(2, 1, image::Rgba([12, 34, 56, 255]));

        let (image, preview) = prepare_image(rgba.clone(), None).unwrap();
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(
            image::load_from_memory(&image.data).unwrap().to_rgba8(),
            rgba
        );
        assert!(preview.is_none());

        let picker = Picker::halfblocks();
        let (_, preview) = prepare_image(rgba, Some(&picker)).unwrap();
        assert!(preview.is_some());
    }

    #[test]
    fn image_paste_shortcut_matches_platform_modifiers() {
        #[cfg(target_os = "macos")]
        {
            assert!(is_image_paste_key(KeyCode::Char('v'), KeyModifiers::SUPER));
            assert!(is_image_paste_key(
                KeyCode::Char('V'),
                KeyModifiers::CONTROL
            ));
            assert!(!is_image_paste_key(KeyCode::Char('x'), KeyModifiers::SUPER));
            assert!(!is_image_paste_key(KeyCode::Char('v'), KeyModifiers::ALT));
        }

        #[cfg(not(target_os = "macos"))]
        {
            assert!(is_image_paste_key(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL
            ));
            assert!(!is_image_paste_key(KeyCode::Char('v'), KeyModifiers::SUPER));
            assert!(!is_image_paste_key(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ));
        }
    }
}
