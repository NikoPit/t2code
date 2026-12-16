use super::super::threads::models::ModelPickerTarget;
use clipboard_rs::{Clipboard, ClipboardContext, common::RustImage};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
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
    is_copy_event,
    keys::{self, Binding, Key},
    overlay::{Outcome, Overlay, OverlayContext},
    toast::Toast,
};
use super::{ConversationView, ElicitationCommand, PendingImage, commands};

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

/// What a key on the conversation screen asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConversationIntent {
    /// Puts the selected transcript text on the clipboard.
    CopySelection,
    /// Drops the selection, cancels the run, clears the notifications or leaves the screen,
    /// whichever comes first.
    Cancel,
    ToggleActivityGroups,
    ToggleActivityDetail,
    BackToThreads,
    PreviousSuggestion,
    NextSuggestion,
    AcceptSuggestion,
    CompleteCommand,
    InsertNewline,
    Submit,
    RemovePendingImage,
    PasteImage,
    /// Moves the transcript by that many lines.
    ScrollHistory(i16),
}

/// The state a conversation binding depends on.
#[derive(Debug, Clone, Copy, Default)]
struct ConversationContext {
    /// The transcript selection holds text, which is what the copy shortcut copies.
    copyable: bool,
    /// The composer holds no text, so the keys that act on the empty composer apply.
    composer_empty: bool,
    /// The composer starts with a command, so its suggestions are showing.
    suggestions: bool,
    /// The composer holds the start of a command name that Tab completes.
    completable: bool,
    /// An image waits to be sent, which Backspace takes back again.
    pending_image: bool,
}

fn copyable(context: &ConversationContext) -> bool {
    context.copyable
}

fn composer_empty(context: &ConversationContext) -> bool {
    context.composer_empty
}

fn suggesting(context: &ConversationContext) -> bool {
    context.suggestions
}

fn completable(context: &ConversationContext) -> bool {
    context.completable
}

/// Backspace takes back the last image, but only while the composer is otherwise empty.
fn empty_with_image(context: &ConversationContext) -> bool {
    context.composer_empty && context.pending_image
}

/// Enter with SHIFT, which a terminal reports next to whatever other modifiers are held.
fn shift_enter(key: KeyEvent) -> bool {
    key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT)
}

/// [`is_image_paste_key`] for a whole key event, for the binding that pastes an image.
fn is_image_paste_event(key: KeyEvent) -> bool {
    is_image_paste_key(key.code, key.modifiers)
}

/// The conversation screen's keys, in priority order.
///
/// Copying the transcript selection comes first, because a selection keeps the copy shortcut
/// even while a prompt waits below the popups. Esc carries one intent for the whole screen and
/// its apply resolves the order the meanings had as separate branches. Every binding waits for
/// a press.
const CONVERSATION_BINDINGS: &[Binding<ConversationIntent, ConversationContext>] = &[
    Binding::new(Key::Rule(is_copy_event), ConversationIntent::CopySelection).when(copyable),
    Binding::new(Key::AnyModifiers(KeyCode::Esc), ConversationIntent::Cancel),
    Binding::new(
        Key::Exact(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL.union(KeyModifiers::SHIFT),
        ),
        ConversationIntent::ToggleActivityGroups,
    ),
    Binding::new(
        Key::Exact(KeyCode::Char('t'), KeyModifiers::CONTROL),
        ConversationIntent::ToggleActivityDetail,
    ),
    Binding::new(Key::plain(KeyCode::Left), ConversationIntent::BackToThreads).when(composer_empty),
    Binding::new(
        Key::plain(KeyCode::Up),
        ConversationIntent::PreviousSuggestion,
    )
    .when(suggesting),
    Binding::new(
        Key::plain(KeyCode::Down),
        ConversationIntent::NextSuggestion,
    )
    .when(suggesting),
    Binding::new(
        Key::plain(KeyCode::Tab),
        ConversationIntent::AcceptSuggestion,
    )
    .when(suggesting),
    Binding::new(
        Key::plain(KeyCode::Enter),
        ConversationIntent::AcceptSuggestion,
    )
    .when(suggesting),
    Binding::new(
        Key::plain(KeyCode::Tab),
        ConversationIntent::CompleteCommand,
    )
    .when(completable),
    Binding::new(Key::Rule(shift_enter), ConversationIntent::InsertNewline),
    Binding::new(
        Key::AnyModifiers(KeyCode::Enter),
        ConversationIntent::Submit,
    ),
    Binding::new(
        Key::plain(KeyCode::Backspace),
        ConversationIntent::RemovePendingImage,
    )
    .when(empty_with_image),
    Binding::new(
        Key::Rule(is_image_paste_event),
        ConversationIntent::PasteImage,
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::PageUp),
        ConversationIntent::ScrollHistory(5),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::PageDown),
        ConversationIntent::ScrollHistory(-5),
    ),
];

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
        let context = self.conversation_context();
        match keys::resolve(CONVERSATION_BINDINGS, key, &context) {
            Some(intent) => self.apply_conversation_intent(intent),
            // Neither the screen nor the app binds the key, so the composer takes it.
            None => self
                .handle_app_key(key)
                .unwrap_or_else(|| self.handle_composer_key(key)),
        }
    }

    /// The state the conversation screen's bindings read.
    fn conversation_context(&self) -> ConversationContext {
        ConversationContext {
            copyable: self.conversation.selection.text().is_some(),
            composer_empty: self
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty()),
            suggestions: !self.command_suggestions().is_empty(),
            completable: commands::complete(&self.composer_text()).is_some(),
            pending_image: !self.conversation.pending_images.is_empty(),
        }
    }

    /// What the composer holds.
    fn composer_text(&self) -> String {
        self.conversation.input.lines().join("\n")
    }

    /// The command suggestions for what the composer holds.
    fn command_suggestions(&self) -> Vec<(commands::Command, &'static str)> {
        commands::suggestions(&self.composer_text()).collect()
    }

    /// Applies the intent a key on the conversation screen carries and returns the effects the
    /// loop has to perform for it.
    fn apply_conversation_intent(&mut self, intent: ConversationIntent) -> Vec<Effect> {
        match intent {
            ConversationIntent::CopySelection => {
                let Some(text) = self.conversation.selection.text() else {
                    return Vec::new();
                };
                self.quit_deadline = None;
                vec![Effect::CopyToClipboard(text.to_owned())]
            }
            ConversationIntent::Cancel => self.cancel_conversation(),
            ConversationIntent::ToggleActivityGroups => {
                self.conversation.expanded_activity_groups =
                    !self.conversation.expanded_activity_groups;
                self.conversation.invalidate_transcript_cache();
                Vec::new()
            }
            ConversationIntent::ToggleActivityDetail => {
                self.conversation.full_activity_details = !self.conversation.full_activity_details;
                self.conversation.invalidate_transcript_cache();
                Vec::new()
            }
            ConversationIntent::BackToThreads => self.show_threads(),
            ConversationIntent::PreviousSuggestion => {
                let suggestions = self.command_suggestions();
                self.conversation.command_suggestion_selected = self
                    .conversation
                    .command_suggestion_selected
                    .checked_sub(1)
                    .unwrap_or(suggestions.len() - 1);
                Vec::new()
            }
            ConversationIntent::NextSuggestion => {
                let suggestions = self.command_suggestions();
                self.conversation.command_suggestion_selected =
                    (self.conversation.command_suggestion_selected + 1) % suggestions.len();
                Vec::new()
            }
            ConversationIntent::AcceptSuggestion => {
                let suggestions = self.command_suggestions();
                let index = self
                    .conversation
                    .command_suggestion_selected
                    .min(suggestions.len() - 1);
                self.conversation.reset_prompt_history_navigation();
                self.conversation
                    .set_input_text(suggestions[index].0.name());
                self.conversation.command_suggestion_selected = 0;
                Vec::new()
            }
            ConversationIntent::CompleteCommand => {
                if let Some(completed) = commands::complete(&self.composer_text()) {
                    self.conversation.reset_prompt_history_navigation();
                    self.conversation.set_input_text(completed);
                }
                Vec::new()
            }
            ConversationIntent::InsertNewline => {
                self.conversation.reset_prompt_history_navigation();
                self.conversation.input.insert_newline();
                Vec::new()
            }
            ConversationIntent::Submit => {
                self.conversation.reset_prompt_history_navigation();
                vec![Effect::SubmitPrompt]
            }
            ConversationIntent::RemovePendingImage => {
                self.conversation.remove_last_pending_image();
                Vec::new()
            }
            ConversationIntent::PasteImage => self.paste_image(),
            ConversationIntent::ScrollHistory(lines) => {
                self.conversation.scroll_history_lines(lines);
                Vec::new()
            }
        }
    }

    /// Handles Esc on the conversation screen: it drops the transcript selection, cancels the
    /// running turn, clears the notifications, and otherwise leaves the screen, in that order.
    fn cancel_conversation(&mut self) -> Vec<Effect> {
        if self.conversation.selection.active() {
            self.conversation.selection.clear();
            return Vec::new();
        }
        if self.app.cancel_run() || self.toasts.clear() {
            return Vec::new();
        }
        self.show_threads()
    }

    /// Hands a key that neither the screen nor the app binds to the composer: prompt history,
    /// the transcript scroll, then the text area itself. The composer takes presses only, so a
    /// repeat of a key nothing claims does not type.
    fn handle_composer_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind != KeyEventKind::Press {
            return Vec::new();
        }
        if !self.handle_prompt_history_key(key)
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

/// What a key asks of the approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalIntent {
    Allow,
    Deny,
    /// Moves the transcript by that many lines.
    ScrollHistory(i16),
    /// Acts on the conversation rather than on the approval, so it keeps falling through.
    Forward,
}

/// The state an approval binding depends on.
struct ApprovalContext {
    /// The composer holds no text, so a bare Left would leave the conversation.
    composer_empty: bool,
}

fn empty_composer(context: &ApprovalContext) -> bool {
    context.composer_empty
}

/// The approval prompt's keys, in priority order.
const APPROVAL_BINDINGS: &[Binding<ApprovalIntent, ApprovalContext>] = &[
    // Esc cancels the run, Ctrl+T toggles activity detail, a bare Left leaves the conversation
    // and the copy shortcut copies the selection. All of them act on the conversation rather
    // than on the approval, so the approval lets them through.
    Binding::new(Key::AnyModifiers(KeyCode::Esc), ApprovalIntent::Forward),
    Binding::new(
        Key::Exact(KeyCode::Char('t'), KeyModifiers::CONTROL),
        ApprovalIntent::Forward,
    ),
    Binding::new(
        Key::Exact(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL.union(KeyModifiers::SHIFT),
        ),
        ApprovalIntent::Forward,
    ),
    Binding::new(Key::plain(KeyCode::Left), ApprovalIntent::Forward).when(empty_composer),
    Binding::new(Key::Rule(is_copy_event), ApprovalIntent::Forward),
    Binding::new(
        Key::AnyModifiers(KeyCode::PageUp),
        ApprovalIntent::ScrollHistory(5),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::PageDown),
        ApprovalIntent::ScrollHistory(-5),
    ),
    Binding::new(Key::AnyModifiers(KeyCode::Char('y')), ApprovalIntent::Allow),
    Binding::new(Key::AnyModifiers(KeyCode::Char('Y')), ApprovalIntent::Allow),
    Binding::new(Key::AnyModifiers(KeyCode::Char('n')), ApprovalIntent::Deny),
    Binding::new(Key::AnyModifiers(KeyCode::Char('N')), ApprovalIntent::Deny),
];

fn handle_approval_key(key: KeyEvent, ctx: &mut OverlayContext<'_>) -> Outcome {
    let context = ApprovalContext {
        composer_empty: ctx
            .conversation
            .input
            .lines()
            .iter()
            .all(|line| line.is_empty()),
    };
    match keys::resolve(APPROVAL_BINDINGS, key, &context) {
        Some(ApprovalIntent::Forward) => Outcome::Ignored,
        Some(ApprovalIntent::ScrollHistory(lines)) => {
            ctx.conversation.scroll_history_lines(lines);
            Outcome::Consumed
        }
        Some(ApprovalIntent::Allow) => respond_to_approval(ApprovalDecision::Allow, ctx),
        Some(ApprovalIntent::Deny) => respond_to_approval(ApprovalDecision::Deny, ctx),
        // Nothing else reaches the conversation while an approval waits.
        None => Outcome::Consumed,
    }
}

/// Answers the request an agent is blocked on and reports the key as taken.
fn respond_to_approval(decision: ApprovalDecision, ctx: &mut OverlayContext<'_>) -> Outcome {
    if let Some(approval) = ctx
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
            Event::Key(key) => handle_elicitation_key(*key, &request, ctx),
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

/// What a key asks of the elicitation prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElicitationIntent {
    /// Acts on the conversation rather than on the prompt, so it keeps falling through.
    Forward,
    /// Answers the request with a cancel.
    Cancel,
    /// Moves the transcript by that many lines.
    ScrollHistory(i16),
    /// Goes to the form, which owns its own keys.
    Form,
}

/// The state an elicitation binding depends on.
struct ElicitationContext {
    /// The transcript selection holds text for the copy shortcut to copy.
    copyable: bool,
    /// The transcript selects text, so Esc drops the selection first.
    selecting: bool,
}

fn has_copy_selection(context: &ElicitationContext) -> bool {
    context.copyable
}

fn selecting(context: &ElicitationContext) -> bool {
    context.selecting
}

/// The elicitation prompt's keys, in priority order.
const ELICITATION_BINDINGS: &[Binding<ElicitationIntent, ElicitationContext>] = &[
    // A selection keeps the copy shortcut and Esc, exactly as they are without a prompt.
    Binding::new(Key::Rule(is_copy_event), ElicitationIntent::Forward).when(has_copy_selection),
    Binding::new(Key::AnyModifiers(KeyCode::Esc), ElicitationIntent::Forward).when(selecting),
    Binding::new(
        Key::AnyModifiers(KeyCode::PageUp),
        ElicitationIntent::ScrollHistory(5),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::PageDown),
        ElicitationIntent::ScrollHistory(-5),
    ),
    // Ctrl+C dismisses the prompt instead of asking to quit t2code.
    Binding::new(
        Key::Exact(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ElicitationIntent::Cancel,
    ),
    Binding::new(
        Key::Exact(KeyCode::Char('C'), KeyModifiers::CONTROL),
        ElicitationIntent::Cancel,
    ),
    Binding::new(Key::AnyModifiers(KeyCode::Esc), ElicitationIntent::Cancel),
    // The form takes every other key, and only on a press.
    Binding::new(Key::Any, ElicitationIntent::Form),
];

fn handle_elicitation_key(
    key: KeyEvent,
    request: &ElicitationRequest,
    ctx: &mut OverlayContext<'_>,
) -> Outcome {
    let context = ElicitationContext {
        copyable: ctx.conversation.selection.text().is_some(),
        selecting: ctx.conversation.selection.active(),
    };
    match keys::resolve(ELICITATION_BINDINGS, key, &context) {
        Some(ElicitationIntent::Forward) => return Outcome::Ignored,
        Some(ElicitationIntent::Cancel) => {
            ctx.effects.push(Effect::RespondToElicitation {
                id: request.id.clone(),
                action: ElicitationAction::Cancel,
            });
            return Outcome::Consumed;
        }
        Some(ElicitationIntent::ScrollHistory(lines)) => {
            ctx.conversation.scroll_history_lines(lines);
            return Outcome::Consumed;
        }
        Some(ElicitationIntent::Form) => {}
        None => return Outcome::Consumed,
    }
    let command = ctx
        .conversation
        .sync_elicitation(Some(request))
        .and_then(|state| state.handle_key(request, key));
    match command {
        Some(ElicitationCommand::Respond(action)) => {
            ctx.effects.push(Effect::RespondToElicitation {
                id: request.id.clone(),
                action,
            });
        }
        Some(ElicitationCommand::OpenUrl(url)) => {
            ctx.effects.push(Effect::OpenUrl {
                url,
                elicitation: Some(request.clone()),
            });
        }
        None => {}
    }
    Outcome::Consumed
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
                KeyModifiers::CONTROL.union(KeyModifiers::SHIFT)
            ));
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn conversation(key: KeyEvent, context: &ConversationContext) -> Option<ConversationIntent> {
        keys::resolve(CONVERSATION_BINDINGS, key, context)
    }

    #[test]
    fn conversation_bindings_resolve_to_their_intents() {
        let typing = ConversationContext::default();
        let empty: ConversationContext = ConversationContext {
            composer_empty: true,
            ..typing
        };
        let copyable = ConversationContext {
            copyable: true,
            ..typing
        };
        for (key, context, expected) in [
            (
                KeyEvent::new(KeyCode::Esc, KeyModifiers::CONTROL),
                typing,
                Some(ConversationIntent::Cancel),
            ),
            (
                KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                typing,
                Some(ConversationIntent::ToggleActivityDetail),
            ),
            (
                KeyEvent::new(
                    KeyCode::Char('t'),
                    KeyModifiers::CONTROL.union(KeyModifiers::SHIFT),
                ),
                typing,
                Some(ConversationIntent::ToggleActivityGroups),
            ),
            (
                press(KeyCode::Enter),
                typing,
                Some(ConversationIntent::Submit),
            ),
            (
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                typing,
                Some(ConversationIntent::InsertNewline),
            ),
            (
                press(KeyCode::PageUp),
                typing,
                Some(ConversationIntent::ScrollHistory(5)),
            ),
            (
                press(KeyCode::PageDown),
                typing,
                Some(ConversationIntent::ScrollHistory(-5)),
            ),
            (press(KeyCode::Left), typing, None),
            (
                press(KeyCode::Left),
                empty,
                Some(ConversationIntent::BackToThreads),
            ),
            // The copy shortcut only means copying when there is a selection to copy.
            (
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                typing,
                None,
            ),
            (
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                copyable,
                Some(ConversationIntent::CopySelection),
            ),
            (
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER),
                copyable,
                Some(ConversationIntent::CopySelection),
            ),
            // The composer keeps everything the table does not claim.
            (press(KeyCode::Char('x')), typing, None),
            (press(KeyCode::Backspace), typing, None),
        ] {
            assert_eq!(
                conversation(key, &context),
                expected,
                "{key:?} in {context:?}"
            );
        }
    }

    #[test]
    fn the_command_suggestions_own_the_keys_that_pick_them() {
        let suggestions = ConversationContext {
            suggestions: true,
            ..ConversationContext::default()
        };
        let completable = ConversationContext {
            completable: true,
            ..ConversationContext::default()
        };
        for (key, context, expected) in [
            (
                press(KeyCode::Up),
                suggestions,
                Some(ConversationIntent::PreviousSuggestion),
            ),
            (
                press(KeyCode::Down),
                suggestions,
                Some(ConversationIntent::NextSuggestion),
            ),
            (
                press(KeyCode::Tab),
                suggestions,
                Some(ConversationIntent::AcceptSuggestion),
            ),
            (
                press(KeyCode::Enter),
                suggestions,
                Some(ConversationIntent::AcceptSuggestion),
            ),
            // SHIFT+Enter still starts a new line while the suggestions are showing.
            (
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                suggestions,
                Some(ConversationIntent::InsertNewline),
            ),
            (press(KeyCode::Up), completable, None),
            (
                press(KeyCode::Tab),
                completable,
                Some(ConversationIntent::CompleteCommand),
            ),
        ] {
            assert_eq!(conversation(key, &context), expected, "{key:?}");
        }
    }

    #[test]
    fn backspace_takes_back_a_pending_image_and_the_platform_pastes_one() {
        let pending = ConversationContext {
            composer_empty: true,
            pending_image: true,
            ..ConversationContext::default()
        };
        assert_eq!(
            conversation(press(KeyCode::Backspace), &pending),
            Some(ConversationIntent::RemovePendingImage)
        );
        let paste = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert!(is_image_paste_key(paste.code, paste.modifiers));
        assert_eq!(
            conversation(paste, &ConversationContext::default()),
            Some(ConversationIntent::PasteImage)
        );
    }

    #[test]
    fn the_conversation_screen_waits_for_presses() {
        let repeat = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        let suggestions = ConversationContext {
            suggestions: true,
            ..ConversationContext::default()
        };
        for (key, context) in [
            (repeat(KeyCode::Enter), ConversationContext::default()),
            (repeat(KeyCode::Esc), ConversationContext::default()),
            (repeat(KeyCode::Down), suggestions),
        ] {
            assert_eq!(conversation(key, &context), None, "{key:?}");
        }
    }

    #[test]
    fn the_approval_prompt_forwards_the_keys_that_act_on_the_conversation() {
        let typing = ApprovalContext {
            composer_empty: false,
        };
        let empty = ApprovalContext {
            composer_empty: true,
        };
        let resolve = |key: KeyEvent, context: &ApprovalContext| {
            keys::resolve(APPROVAL_BINDINGS, key, context)
        };
        for key in [
            press(KeyCode::Esc),
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            KeyEvent::new(
                KeyCode::Char('t'),
                KeyModifiers::CONTROL.union(KeyModifiers::SHIFT),
            ),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            press(KeyCode::Left),
        ] {
            assert_eq!(
                resolve(key, &empty),
                Some(ApprovalIntent::Forward),
                "{key:?}"
            );
        }
        // A composer that holds text uses Left itself.
        assert_eq!(resolve(press(KeyCode::Left), &typing), None);
        for (key, expected) in [
            (press(KeyCode::Char('y')), ApprovalIntent::Allow),
            (
                KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
                ApprovalIntent::Allow,
            ),
            (press(KeyCode::Char('n')), ApprovalIntent::Deny),
            (
                KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT),
                ApprovalIntent::Deny,
            ),
            (press(KeyCode::PageUp), ApprovalIntent::ScrollHistory(5)),
            (press(KeyCode::PageDown), ApprovalIntent::ScrollHistory(-5)),
        ] {
            assert_eq!(resolve(key, &typing), Some(expected), "{key:?}");
        }
        // Everything else belongs to the prompt, which swallows it.
        for key in [press(KeyCode::Char('x')), press(KeyCode::Enter)] {
            assert_eq!(resolve(key, &typing), None, "{key:?}");
        }
    }

    #[test]
    fn the_elicitation_prompt_forwards_a_selection_and_the_form_takes_the_rest() {
        let plain = ElicitationContext {
            copyable: false,
            selecting: false,
        };
        let copyable = ElicitationContext {
            copyable: true,
            ..plain
        };
        let selecting = ElicitationContext {
            copyable: false,
            selecting: true,
        };
        let resolve = |key: KeyEvent, context: &ElicitationContext| {
            keys::resolve(ELICITATION_BINDINGS, key, context)
        };

        assert_eq!(
            resolve(press(KeyCode::Esc), &plain),
            Some(ElicitationIntent::Cancel)
        );
        assert_eq!(
            resolve(press(KeyCode::Esc), &selecting),
            Some(ElicitationIntent::Forward)
        );
        assert_eq!(
            resolve(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &copyable
            ),
            Some(ElicitationIntent::Forward)
        );
        // Ctrl+C dismisses the prompt instead of asking to quit t2code.
        assert_eq!(
            resolve(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &plain
            ),
            Some(ElicitationIntent::Cancel)
        );
        for key in [press(KeyCode::PageUp), press(KeyCode::PageDown)] {
            assert!(matches!(
                resolve(key, &plain),
                Some(ElicitationIntent::ScrollHistory(_))
            ));
        }
        // The form takes every other key, but only on a press.
        for key in [
            press(KeyCode::Char('y')),
            press(KeyCode::Char('o')),
            press(KeyCode::Enter),
            press(KeyCode::Tab),
        ] {
            assert_eq!(
                resolve(key, &plain),
                Some(ElicitationIntent::Form),
                "{key:?}"
            );
        }
        let repeat =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(resolve(repeat, &plain), None);
    }
}
