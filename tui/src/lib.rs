mod conversation;
mod footer;
mod loading;
mod markdown;
mod mode;
mod selection;
mod threads;
mod toast;
mod wrapping;

#[cfg(test)]
mod test_support;

use std::{
    hash::{Hash, Hasher},
    path::PathBuf,
    time::Duration,
};

use anyhow::Result;
use base64::{Engine, prelude::BASE64_STANDARD};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
};
use futures_util::{
    Stream, StreamExt,
    future::{join_all, poll_fn},
};
use ratatui::{DefaultTerminal, Terminal, backend::Backend};
use ratatui_image::picker::{Picker, ProtocolType};
use tokio::{
    sync::mpsc,
    time::{Instant, MissedTickBehavior},
};

use conversation::{
    ClipboardImageLoader, ConversationLocation, ConversationView, load_clipboard_image,
};
use mode::Mode;
use t2code_app::{App, Config, threads::HarnessThreadListResult};
use t2code_harness::{Harness, HarnessEvent, HarnessId, HarnessSet, RunEvent};
use threads::{ThreadListView, models::HarnessCatalogResult};

const QUIT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(2);

const THREAD_LOAD_TIMEOUT: Duration = Duration::from_secs(120);

#[cfg(not(test))]
fn notify_for_run_event(event: Option<&RunEvent>) {
    let notification = match event {
        Some(RunEvent::Finished(_)) => Some(("Thread completed", "An agent thread has finished.")),
        Some(RunEvent::ApprovalRequired(_)) => {
            Some(("Approval needed", "An agent is waiting for approval."))
        }
        Some(RunEvent::ElicitationRequired(_)) => {
            Some(("Input needed", "An agent is waiting for your input."))
        }
        _ => None,
    };
    if let Some((title, message)) = notification {
        tokio::task::spawn_blocking(move || {
            let _ = notify_rust::Notification::new()
                .appname("t2code")
                .summary(title)
                .body(message)
                .show();
        });
    }
}

pub(crate) fn spinner_glyph(frame: usize) -> &'static str {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    SPINNER[frame % SPINNER.len()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    /// The first thread listing is in flight and there is nothing to show yet.
    Loading,
    Threads,
    Conversation,
}

/// What the event loop should do after an input event.
enum Step {
    /// Keep running.
    Continue,
    /// Leave the app.
    Quit,
    /// Start `action` against the harness set.
    ThreadAction(threads::ThreadAction),
}

#[cfg(test)]
impl Step {
    /// Whether the event left the app running.
    fn is_continue(&self) -> bool {
        matches!(self, Self::Continue)
    }

    /// Whether the event asked the app to quit.
    fn is_quit(&self) -> bool {
        matches!(self, Self::Quit)
    }
}

/// Display metadata for a registered harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HarnessDescriptor {
    pub(crate) id: HarnessId,
    pub(crate) display_name: String,
}

impl HarnessDescriptor {
    pub(crate) fn new(id: impl Into<HarnessId>, display_name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
        }
    }
}

struct Tui {
    app: App,
    screen: Screen,
    harnesses: Vec<HarnessDescriptor>,
    threads: ThreadListView,
    pending_thread_refresh: Option<Vec<HarnessThreadListResult>>,
    conversation: ConversationView,
    toasts: toast::Toasts,
    image_picker: Option<Picker>,
    clipboard_image_loader: ClipboardImageLoader,
    spinner_frame: usize,
    quit_deadline: Option<Instant>,
}

fn draft_path(working_dir: &std::path::Path, harness_id: &str, thread_id: &str) -> Option<PathBuf> {
    let state_dir = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    working_dir.hash(&mut hasher);
    harness_id.hash(&mut hasher);
    thread_id.hash(&mut hasher);
    Some(
        state_dir
            .join("t2code/drafts")
            .join(format!("{:016x}.txt", hasher.finish())),
    )
}

impl Tui {
    fn new(working_dir: PathBuf, harnesses: Vec<HarnessDescriptor>, config: Config) -> Self {
        Self {
            app: App::new(working_dir, config),
            screen: Screen::Threads,
            harnesses,
            threads: ThreadListView::default(),
            pending_thread_refresh: None,
            conversation: ConversationView::default(),
            toasts: toast::Toasts::default(),
            image_picker: None,
            clipboard_image_loader: load_clipboard_image,
            spinner_frame: 0,
            quit_deadline: None,
        }
    }

    fn default_harness_id(&self) -> HarnessId {
        self.harnesses
            .first()
            .map(|descriptor| descriptor.id.clone())
            .unwrap_or_else(|| HarnessId::from("test"))
    }

    /// Shows the screen drawn while the initial thread listing is in flight.
    fn show_loading(&mut self) {
        self.screen = Screen::Loading;
    }

    fn spinner_active(&self) -> bool {
        match self.screen {
            Screen::Loading => true,
            Screen::Threads => self.app.threads().active_operation().is_some(),
            Screen::Conversation => matches!(
                self.app
                    .conversation()
                    .focused_session()
                    .expect("thread is open")
                    .status
                    .as_ref(),
                Some(status) if status.show_spinner()
            ),
        }
    }

    fn reset_quit_on_input(&mut self, event: &Event) {
        match event {
            Event::Key(key)
                if key.kind != KeyEventKind::Release
                    && !(is_copy_key(key.code, key.modifiers)
                        && key.modifiers == KeyModifiers::CONTROL) =>
            {
                self.quit_deadline = None;
            }
            Event::Paste(_) => self.quit_deadline = None,
            _ => {}
        }
    }

    fn confirm_quit(&mut self) -> Step {
        let now = Instant::now();
        if self.quit_deadline.is_some_and(|deadline| now < deadline) {
            return Step::Quit;
        }
        self.quit_deadline = Some(now + QUIT_CONFIRMATION_TIMEOUT);
        Step::Continue
    }

    /// Handles one input event and reports what the loop should do about it.
    ///
    /// [`Tui::mode`] decides which surface sees the event, so a popup claims its keys before
    /// the screen underneath and before the keys that act on the whole app.
    async fn handle_terminal_event(
        &mut self,
        event: Event,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Step {
        let Event::Key(key) = event else {
            let mode = self.mode();
            self.reset_quit_on_input(&event);
            return self.handle_background_event(mode, event, harnesses).await;
        };
        self.reset_quit_on_input(&event);
        // A release never acts, and a held key only repeats where the mode allows it.
        if key.kind == KeyEventKind::Release
            || key.kind == KeyEventKind::Repeat && !self.allows_repeat(key)
        {
            return Step::Continue;
        }
        match self.mode() {
            Mode::QuitConfirm => self.handle_app_key(key).unwrap_or(Step::Continue),
            Mode::Picker => self.handle_picker_event(event),
            Mode::PermissionPicker => {
                self.conversation.permissions.handle_key(key, &mut self.app);
                Step::Continue
            }
            Mode::ArchiveConfirm => self.handle_archive_confirm_event(&event),
            Mode::Approval => self.handle_approval_event(key).await,
            Mode::Elicitation => self.handle_elicitation_event(key).await,
            Mode::ContextUsage => {
                if key.code == KeyCode::Esc
                    || (key.code == KeyCode::Char('q') && key.modifiers.is_empty())
                {
                    self.conversation.context_open = false;
                }
                Step::Continue
            }
            Mode::Menu => {
                if let Some(action) = self.thread_action_for_event(&event) {
                    return Step::ThreadAction(action);
                }
                if let Some(step) = self.handle_app_key(key) {
                    return step;
                }
                self.handle_threads_event(event).await;
                Step::Continue
            }
            // The search field takes the letters the menu would use, so it takes the keys that
            // act on the whole app as well.
            Mode::MenuSearch => {
                if let Some(action) = self.thread_action_for_event(&event) {
                    return Step::ThreadAction(action);
                }
                self.handle_threads_event(event).await;
                Step::Continue
            }
            Mode::Conversation => {
                if let Some(step) = self.handle_app_key(key) {
                    return step;
                }
                self.handle_conversation_event(event, harnesses).await;
                Step::Continue
            }
            Mode::Loading => self.handle_app_key(key).unwrap_or(Step::Continue),
        }
    }

    /// Routes the events that carry no key: a paste, a mouse report or a resize.
    ///
    /// A popup owns text input, not the mouse, so pastes follow `mode` while mouse and resize
    /// events keep going to the screen underneath.
    async fn handle_background_event(
        &mut self,
        mode: Mode,
        event: Event,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Step {
        if let Event::Paste(text) = event {
            match mode {
                Mode::Picker => return self.handle_picker_event(Event::Paste(text)),
                Mode::MenuSearch => self.handle_thread_search_paste(&text),
                Mode::Elicitation => self.handle_elicitation_paste(&text),
                Mode::Conversation => self.handle_conversation_paste(text),
                Mode::Loading
                | Mode::Menu
                | Mode::PermissionPicker
                | Mode::ArchiveConfirm
                | Mode::Approval
                | Mode::ContextUsage
                | Mode::QuitConfirm => {}
            }
            return Step::Continue;
        }
        if self.threads.models.is_open() {
            return self.handle_picker_event(event);
        }
        match self.screen {
            Screen::Loading => {}
            Screen::Threads => self.handle_threads_event(event).await,
            Screen::Conversation => self.handle_conversation_event(event, harnesses).await,
        }
        Step::Continue
    }

    fn handle_picker_event(&mut self, event: Event) -> Step {
        self.threads.models.handle_event(event, &mut self.app);
        if let Some(error) = self.threads.models.take_save_error() {
            self.toasts.error(error);
        }
        Step::Continue
    }

    /// The confirmation answers only its own keys: `y` archives and Escape backs out.
    /// Everything else, `q` included, is swallowed so a popup cannot quit the app.
    fn handle_archive_confirm_event(&mut self, event: &Event) -> Step {
        match self.thread_action_for_event(event) {
            Some(action) => Step::ThreadAction(action),
            None => Step::Continue,
        }
    }

    /// Handles the keys that act on the whole app, and reports `None` for every other key.
    fn handle_app_key(&mut self, key: KeyEvent) -> Option<Step> {
        if is_copy_key(key.code, key.modifiers) {
            if self.screen == Screen::Conversation
                && let Some(text) = self.conversation.selection.text()
            {
                self.quit_deadline = None;
                copy_to_clipboard(&text);
                return Some(Step::Continue);
            }
            if key.modifiers == KeyModifiers::CONTROL {
                return Some(self.confirm_quit());
            }
            return Some(Step::Continue);
        }
        if matches!(self.screen, Screen::Threads | Screen::Loading)
            && !self.threads.models.is_open()
            && key.code == KeyCode::Char('q')
            && key.modifiers.is_empty()
        {
            return Some(Step::Quit);
        }
        None
    }

    /// Keys that still reach the conversation around a popup: the activity details, leaving to
    /// the thread menu and the copy shortcut. Reports whether the key was handled here.
    fn handle_dialogue_passthrough(&mut self, key: KeyEvent, may_leave: bool) -> bool {
        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.expanded_activity_groups =
                    !self.conversation.expanded_activity_groups;
            } else {
                self.conversation.full_activity_details = !self.conversation.full_activity_details;
            }
            self.conversation.invalidate_transcript_cache();
            return true;
        }
        if may_leave
            && key.code == KeyCode::Left
            && key.modifiers.is_empty()
            && self
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty())
        {
            self.show_threads();
            return true;
        }
        false
    }

    async fn handle_approval_event(&mut self, key: KeyEvent) -> Step {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if !self.app.cancel_run() && !self.toasts.clear() {
                self.show_threads();
            }
            return Step::Continue;
        }
        if let Some(step) = self.handle_app_key(key) {
            return step;
        }
        if !self.handle_dialogue_passthrough(key, true) {
            self.handle_approval_key(key).await;
        }
        Step::Continue
    }

    async fn handle_elicitation_event(&mut self, key: KeyEvent) -> Step {
        if key.code == KeyCode::Esc {
            self.handle_elicitation_key(key).await;
            return Step::Continue;
        }
        if let Some(step) = self.handle_app_key(key) {
            return step;
        }
        if !self.handle_dialogue_passthrough(key, false) {
            self.handle_elicitation_key(key).await;
        }
        Step::Continue
    }

    #[cfg(test)]
    fn apply_run_update(&mut self, event: Option<RunEvent>) {
        let session_id = self
            .app
            .conversation()
            .focused_id()
            .expect("thread is open");
        self.apply_session_run_update(t2code_app::conversation::RunUpdate { session_id, event });
    }

    fn apply_session_run_update(&mut self, update: t2code_app::conversation::RunUpdate) {
        #[cfg(not(test))]
        notify_for_run_event(update.event.as_ref());
        let mut selected_thread = (self.screen == Screen::Threads)
            .then(|| self.selected_thread().cloned())
            .flatten();
        if let Some(RunEvent::ThreadIdChanged(id)) = &update.event
            && let Some(selected) = &mut selected_thread
            && let Some(current) = self
                .app
                .conversation()
                .session(update.session_id)
                .and_then(|session| session.current_thread.as_ref())
            && selected.same_thread(current)
        {
            selected.id.clone_from(id);
        }
        let focused_session = self.app.conversation().focused_id() == Some(update.session_id);
        let steer_rejected =
            if focused_session && let Some(RunEvent::SteerRejected { error, .. }) = &update.event {
                Some(format!("Could not steer: {error}"))
            } else {
                None
            };
        let transcript_changed = focused_session
            && matches!(
                &update.event,
                Some(
                    RunEvent::AssistantTextDelta { .. }
                        | RunEvent::AssistantMessage { .. }
                        | RunEvent::Activity { .. }
                        | RunEvent::ActivityRemoved { .. }
                        | RunEvent::SteerAccepted { .. }
                        | RunEvent::Diagnostic(_)
                        | RunEvent::Finished(
                            t2code_harness::RunOutcome::Failed(_)
                                | t2code_harness::RunOutcome::Cancelled
                        )
                ) | None
            );
        if transcript_changed {
            self.conversation.invalidate_transcript_cache();
        }
        self.app
            .apply_session_run_update(update.session_id, update.event);
        if let Some(error) = steer_rejected {
            self.toasts.error(error);
        }
        if self.screen == Screen::Conversation
            && self.app.conversation().focused_id() == Some(update.session_id)
        {
            // Output arriving in the visible conversation counts as viewed.
            // A focused thread can also be hidden behind the threads menu.
            self.app.mark_focused_completion_seen();
        }
        if let Some(selected) = selected_thread {
            self.restore_thread_selection(Some(&selected));
        }
        if self.app.conversation().focused_id() == Some(update.session_id) {
            self.restore_unconfirmed_steer();
        }
    }

    fn restore_unconfirmed_steer(&mut self) {
        if !self
            .conversation
            .input
            .lines()
            .iter()
            .all(|line| line.is_empty())
        {
            return;
        }
        if !self.conversation.pending_images.is_empty() {
            return;
        }
        let Some(pending) = self.app.take_failed_steer() else {
            return;
        };
        if let Some(previews) = self
            .app
            .conversation()
            .focused_id()
            .and_then(|id| self.conversation.sent_image_previews.get_mut(&id))
        {
            previews.remove(&format!("accepted-{}", pending.id).into());
        }
        self.conversation.input.insert_str(&pending.text);
        for image in pending.images {
            let preview = self
                .image_picker
                .as_ref()
                .and_then(|picker| crate::conversation::image_preview(picker, &image));
            self.conversation.add_pasted_image(image, preview);
        }
        self.conversation.history_scroll = 0;
    }

    fn current_draft_path(&self) -> Option<PathBuf> {
        let session = self.app.conversation().focused_session()?;
        let thread = session.current_thread.as_ref()?;
        let working_dir = thread
            .working_dir
            .as_deref()
            .unwrap_or(self.app.working_dir());
        draft_path(working_dir, thread.harness_id.as_ref(), &thread.id)
    }

    fn load_current_draft(&mut self) {
        let Some(path) = self.current_draft_path() else {
            return;
        };
        if let Ok(draft) = std::fs::read_to_string(path) {
            self.conversation.restore_draft(&draft);
        }
    }

    fn save_current_draft(&mut self) {
        if self.screen != Screen::Conversation {
            return;
        }
        let Some(path) = self.current_draft_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        let result = std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::write(&path, self.conversation.input.lines().join("\n")));
        if let Err(error) = result {
            self.toasts.error(format!("Could not save draft: {error}"));
        }
    }
}

/// Puts `text` on the terminal clipboard, through tmux when the app runs inside it.
fn copy_to_clipboard(text: &str) {
    let payload = BASE64_STANDARD.encode(text);
    let sequence = if std::env::var_os("TMUX").is_some() {
        format!("\x1bPtmux;\x1b\x1b]52;c;{payload}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{payload}\x07")
    };
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(sequence.as_bytes());
    let _ = stdout.flush();
}

fn is_copy_key(code: KeyCode, modifiers: KeyModifiers) -> bool {
    matches!(code, KeyCode::Char('c' | 'C'))
        && (modifiers == KeyModifiers::CONTROL
            || modifiers == KeyModifiers::SUPER
            || modifiers == (KeyModifiers::SUPER | KeyModifiers::SHIFT))
}

fn is_quit_key(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.kind == KeyEventKind::Press
                && is_copy_key(key.code, key.modifiers)
                && key.modifiers == KeyModifiers::CONTROL
    )
}

fn draw(frame: &mut ratatui::Frame<'_>, ui: &mut Tui) {
    let quit_pending = ui.quit_deadline.is_some();
    let has_toast = quit_pending || !ui.toasts.is_empty();
    let reserved_top_left_width = match ui.screen {
        Screen::Loading => {
            loading::draw(frame, ui.spinner_frame);
            0
        }
        Screen::Threads => {
            ui.threads.draw(frame, &ui.app, ui.spinner_frame, has_toast);
            "Threads ".len() as u16
        }
        Screen::Conversation => {
            let conversation = ui
                .app
                .conversation()
                .focused_session()
                .expect("thread is open");
            let worktree_source = conversation
                .current_thread
                .as_ref()
                .and_then(|thread| thread.working_dir.as_deref())
                .and_then(|working_dir| ui.app.worktree_source_directory(working_dir));
            let working_dir = conversation
                .current_thread
                .as_ref()
                .and_then(|thread| thread.working_dir.as_deref())
                .unwrap_or(ui.app.working_dir());
            let harness_id = conversation
                .current_thread
                .as_ref()
                .map(|thread| &thread.harness_id)
                .filter(|id| !id.is_empty());
            let location = ConversationLocation {
                working_dir: worktree_source.as_deref().unwrap_or(working_dir),
                in_worktree: worktree_source.is_some(),
            };
            let model_display_name = ui
                .app
                .focused_model_settings()
                .model
                .as_deref()
                .and_then(|id| ui.threads.models.display_name(harness_id, id));
            ui.conversation.draw(
                frame,
                conversation,
                ui.app.conversation().focused_id().expect("thread is open"),
                location,
                ui.spinner_frame,
                ui.app.focused_model_settings(),
                model_display_name,
            );
            ui.threads.models.draw(frame);
            0
        }
    };
    ui.toasts.draw(frame, quit_pending, reserved_top_left_width);
}

enum RuntimeInput {
    Terminal(Option<std::result::Result<Event, std::io::Error>>),
    ThreadsLoaded(Vec<HarnessThreadListResult>),
    ModelsLoaded(Vec<HarnessCatalogResult>),
    ThreadActionFinished(threads::actions::ThreadActionOutcome),
    RunUpdate(Option<t2code_app::conversation::RunUpdate>),
    HarnessEvent(Option<HarnessEvent>),
    AnimationTick,
    QuitConfirmationExpired,
    ToastExpired,
}

pub async fn run(working_dir: PathBuf, harnesses: impl HarnessSet, config: Config) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let keyboard_enhancement_enabled = cfg!(target_os = "macos")
        || matches!(
            crossterm::terminal::supports_keyboard_enhancement(),
            Ok(true)
        );
    let result = async {
        if keyboard_enhancement_enabled {
            execute!(
                std::io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
        run_terminal(&mut terminal, working_dir, harnesses, config).await
    }
    .await;
    if keyboard_enhancement_enabled {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        std::io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture
    );
    ratatui::restore();
    result
}

async fn run_terminal(
    terminal: &mut DefaultTerminal,
    working_dir: PathBuf,
    harnesses: impl HarnessSet,
    config: Config,
) -> Result<()> {
    let harness_labels = harnesses
        .harnesses()
        .into_iter()
        .map(|harness| HarnessDescriptor::new(harness.id(), harness.display_name()))
        .collect();
    let mut ui = Tui::new(working_dir, harness_labels, config);
    ui.image_picker = Picker::from_query_stdio()
        .ok()
        .filter(|picker| picker.protocol_type() != ProtocolType::Halfblocks);
    ui.app.load_state(&harnesses)?;
    ui.threads.models.request_refresh();
    let mut input_events = EventStream::new();
    let result = run_event_loop(&mut ui, terminal, &harnesses, &mut input_events, true, None).await;
    ui.app.shutdown(&harnesses).await;
    result
}

pub(crate) async fn run_event_loop<'a, B, H, S>(
    ui: &mut Tui,
    terminal: &mut Terminal<B>,
    harnesses: &'a H,
    input_events: &mut S,
    load_initial_threads: bool,
    mut pending_action: Option<threads::actions::PendingThreadAction<'a>>,
) -> Result<()>
where
    B: Backend,
    H: HarnessSet + ?Sized,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if load_initial_threads {
        ui.show_loading();
    }
    let mut thread_load = load_initial_threads
        .then(|| Box::pin(load_threads(ui.app.working_dir().to_path_buf(), harnesses)));
    let mut initial_thread_load_pending = load_initial_threads;
    let mut model_load = None;
    let mut harness_events = harnesses
        .harnesses()
        .into_iter()
        .filter_map(Harness::subscribe)
        .collect::<Vec<_>>();
    let mut spinner_ticks = tokio::time::interval(Duration::from_millis(100));
    spinner_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        if ui.threads.models.refresh_requested && model_load.is_none() {
            ui.threads.models.refresh_requested = false;
            model_load = Some(Box::pin(load_models(
                ui.app.working_dir().to_path_buf(),
                harnesses,
            )));
        }
        if let Some(error) = ui.app.take_unread_thread_store_error() {
            ui.toasts.error(format!("{error:#}"));
        }
        if ui.threads.refresh_requested && thread_load.is_none() {
            ui.threads.refresh_requested = false;
            ui.app.mark_threads_loading();
            thread_load = Some(Box::pin(load_threads(
                ui.app.working_dir().to_path_buf(),
                harnesses,
            )));
        }
        ui.toasts.prune_expired(Instant::now());
        let toast_deadline = ui.toasts.next_deadline();
        terminal
            .draw(|frame| draw(frame, ui))
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;

        let event = tokio::select! {
            _ = async {
                tokio::time::sleep_until(ui.quit_deadline.expect("quit confirmation is pending")).await;
            }, if ui.quit_deadline.is_some() => RuntimeInput::QuitConfirmationExpired,
            _ = async {
                tokio::time::sleep_until(toast_deadline.expect("toast is active")).await;
            }, if toast_deadline.is_some() => RuntimeInput::ToastExpired,
            input = input_events.next() => RuntimeInput::Terminal(input),
            result = async { thread_load.as_mut().expect("thread load is pending").await },
                if thread_load.is_some() => {
                RuntimeInput::ThreadsLoaded(result)
            },
            result = async { model_load.as_mut().expect("model load is pending").await },
                if model_load.is_some() => RuntimeInput::ModelsLoaded(result),
            outcome = async { pending_action.as_mut().expect("thread action is pending").await },
                if pending_action.is_some() => RuntimeInput::ThreadActionFinished(outcome),
            event = ui.app.next_run_event() => RuntimeInput::RunUpdate(event),
            event = next_harness_event(&mut harness_events), if !harness_events.is_empty() => {
                RuntimeInput::HarnessEvent(event)
            }
            _ = spinner_ticks.tick(), if ui.spinner_active() => RuntimeInput::AnimationTick,
        };

        match event {
            RuntimeInput::ModelsLoaded(results) => {
                model_load = None;
                ui.threads.models.apply_catalogs(results, &mut ui.app);
            }
            RuntimeInput::ThreadsLoaded(results) => {
                let initial_load = initial_thread_load_pending;
                initial_thread_load_pending = false;
                thread_load = None;
                ui.threads.refresh_requested = false;
                ui.finish_thread_refresh(results, !initial_load);
            }
            RuntimeInput::ThreadActionFinished(outcome) => {
                pending_action = None;
                ui.finish_thread_action(outcome);
            }
            RuntimeInput::RunUpdate(Some(update)) => ui.apply_session_run_update(update),
            RuntimeInput::RunUpdate(None) => {}
            RuntimeInput::HarnessEvent(Some(event)) => {
                let selected = ui.selected_thread().cloned();
                ui.app.apply_harness_event(event);
                ui.restore_thread_selection(selected.as_ref());
            }
            RuntimeInput::HarnessEvent(None) => {}
            RuntimeInput::QuitConfirmationExpired => ui.quit_deadline = None,
            RuntimeInput::ToastExpired => ui.toasts.prune_expired(Instant::now()),
            RuntimeInput::AnimationTick => {
                ui.spinner_frame = ui.spinner_frame.wrapping_add(1);
            }
            RuntimeInput::Terminal(Some(Ok(event))) => {
                if pending_action.is_some() {
                    // Nothing but a second Ctrl+C gets through while a thread action runs.
                    ui.reset_quit_on_input(&event);
                    if is_quit_key(&event) && matches!(ui.confirm_quit(), Step::Quit) {
                        break;
                    }
                    continue;
                }
                let step = ui.handle_terminal_event(event, harnesses).await;
                ui.save_current_draft();
                match step {
                    Step::Continue => {}
                    Step::Quit => break,
                    Step::ThreadAction(action) => {
                        if matches!(action, threads::ThreadAction::Archive(_)) {
                            thread_load = None;
                        }
                        pending_action = ui.start_thread_action(action, harnesses).await;
                    }
                }
            }
            RuntimeInput::Terminal(Some(Err(error))) => return Err(error.into()),
            RuntimeInput::Terminal(None) => {
                return Err(anyhow::anyhow!("terminal input stream closed"));
            }
        }
    }
    Ok(())
}

async fn next_harness_event(
    receivers: &mut Vec<mpsc::Receiver<HarnessEvent>>,
) -> Option<HarnessEvent> {
    loop {
        if receivers.is_empty() {
            return None;
        }
        let mut closed = None;
        let event = poll_fn(|context| {
            for (index, receiver) in receivers.iter_mut().enumerate() {
                match receiver.poll_recv(context) {
                    std::task::Poll::Ready(Some(event)) => {
                        return std::task::Poll::Ready(Some(event));
                    }
                    std::task::Poll::Ready(None) => {
                        closed = Some(index);
                        return std::task::Poll::Ready(None);
                    }
                    std::task::Poll::Pending => {}
                }
            }
            std::task::Poll::Pending
        })
        .await;
        if let Some(event) = event {
            return Some(event);
        }
        if let Some(index) = closed {
            receivers.swap_remove(index);
        }
    }
}

async fn load_threads(
    working_dir: PathBuf,
    harnesses: &(impl HarnessSet + ?Sized),
) -> Vec<HarnessThreadListResult> {
    t2code_app::threads::list_harness_threads(working_dir, harnesses, Some(THREAD_LOAD_TIMEOUT))
        .await
}

async fn load_models(
    working_dir: PathBuf,
    harnesses: &(impl HarnessSet + ?Sized),
) -> Vec<HarnessCatalogResult> {
    join_all(harnesses.harnesses().into_iter().map(|harness| {
        let working_dir = working_dir.clone();
        async move {
            let harness_id = HarnessId::from(harness.id());
            let harness_name = harness.display_name().to_owned();
            let result =
                tokio::time::timeout(THREAD_LOAD_TIMEOUT, harness.list_models(&working_dir))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("model listing timed out")));
            HarnessCatalogResult {
                harness_id,
                harness_name,
                result,
            }
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        apply_run_event, conversation_ui, dispatch, key, primary_text, test_harnesses,
        test_refresh_results,
    };
    use crossterm::event::KeyEvent;
    use t2code_app::test_support::{focused_session_mut, git_repository, threads_mut};
    use t2code_harness::{
        ActivityStatus, AgentActivity, AgentActivityKind, HarnessThread, RunOutcome,
        SessionCommand, SessionHandle,
        test_support::{TestHarness, test_thread},
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn copy_shortcut_accepts_command_c_for_macos_and_control_c_elsewhere() {
        assert!(is_copy_key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(is_copy_key(KeyCode::Char('c'), KeyModifiers::SUPER));
        assert!(is_copy_key(
            KeyCode::Char('C'),
            KeyModifiers::SUPER | KeyModifiers::SHIFT
        ));
        assert!(!is_copy_key(KeyCode::Char('c'), KeyModifiers::ALT));
    }

    #[test]
    fn transcript_cache_refreshes_after_assistant_text_arrives() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut ui = conversation_ui();
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();

        apply_run_event(
            &mut ui,
            RunEvent::AssistantTextDelta {
                item_id: "answer".into(),
                delta: "New answer".to_owned(),
            },
        );
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("New answer"));
    }

    #[tokio::test]
    async fn escape_clears_a_mouse_selection_without_leaving_the_conversation() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};
        use t2code_app::conversation::TranscriptEntry;

        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .unwrap()
            .transcript
            .push(TranscriptEntry {
                id: "selection-test".into(),
                content: t2code_app::conversation::TranscriptContent::System {
                    text: "hello 你好".into(),
                },
            });
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), 0),
            (MouseEventKind::Drag(MouseButton::Left), 5),
            (MouseEventKind::Up(MouseButton::Left), 5),
        ] {
            dispatch(
                &mut ui,
                Event::Mouse(MouseEvent {
                    kind,
                    column,
                    row: 0,
                    modifiers: KeyModifiers::empty(),
                }),
                &harness,
            )
            .await;
        }
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Conversation);
        assert!(!ui.conversation.selection.active());
    }

    #[tokio::test]
    async fn thread_menu_is_the_default_and_opening_a_thread_loads_its_history() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        assert_eq!(ui.screen, Screen::Threads);
        ui.refresh_threads(&harness).await;
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.threads.selected, 0);
        threads_mut(&mut ui.app).items.push(HarnessThread {
            id: "thread-2".to_owned(),
            ..test_thread()
        });
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.threads.selected, 1);
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "thread-2"
        );
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .transcript
                .len(),
            1
        );
        assert_eq!(
            primary_text(
                &ui.app
                    .conversation()
                    .focused_session()
                    .expect("thread is open")
                    .transcript[0]
            ),
            "Saved prompt"
        );
    }

    #[tokio::test]
    async fn left_returns_to_threads_when_the_composer_is_empty() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();

        dispatch(&mut ui, key(KeyCode::Left), &harness).await;

        assert_eq!(ui.screen, Screen::Threads);
    }

    #[test]
    fn completed_refresh_waits_until_the_thread_menu_is_reopened() {
        let initial_thread = test_thread();
        let refreshed_thread = HarnessThread {
            id: "refreshed-thread".to_owned(),
            ..test_thread()
        };
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.app
            .apply_thread_refresh_results(test_refresh_results(Ok(vec![initial_thread.clone()])));
        ui.threads.selected = 0;
        ui.app.mark_threads_loading();

        ui.finish_thread_refresh(
            test_refresh_results(Ok(vec![refreshed_thread.clone()])),
            true,
        );

        assert_eq!(ui.selected_thread(), Some(&initial_thread));
        assert!(ui.app.threads().active_operation().is_none());

        ui.screen = Screen::Conversation;
        ui.show_threads();

        assert_eq!(ui.selected_thread(), Some(&refreshed_thread));
    }

    #[tokio::test]
    async fn reopening_a_running_thread_reuses_its_session_without_loading_history() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let session_id = ui.app.conversation().focused_id().unwrap();
        let (events, receiver) = mpsc::channel(4);
        let (cmd_tx, _commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }

        dispatch(&mut ui, key(KeyCode::Left), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(ui.app.conversation().focused_id(), Some(session_id));
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .has_active_turn()
        );
        assert!(harness.loaded_threads.lock().unwrap().is_empty());

        events
            .send(RunEvent::AssistantMessage {
                item_id: "message-1".into(),
                text: "still running".to_owned(),
            })
            .await
            .unwrap();
        let update = ui.app.next_run_event().await.unwrap();
        ui.apply_session_run_update(update);
        assert_eq!(
            primary_text(
                &ui.app
                    .conversation()
                    .focused_session()
                    .expect("thread is open")
                    .transcript[0]
            ),
            "still running"
        );
    }

    #[tokio::test]
    async fn left_can_switch_threads_while_a_run_waits_for_approval() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, receiver) = mpsc::channel(4);
        let (cmd_tx, _commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }
        ui.app.apply_run_event(RunEvent::ApprovalRequired(
            t2code_harness::ApprovalRequest {
                id: "approval-1".to_owned(),
                description: "Run the command".to_owned(),
                can_allow_for_session: false,
            },
        ));

        dispatch(&mut ui, key(KeyCode::Left), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .approvals
                .len(),
            1
        );
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .has_active_turn()
        );
    }

    #[tokio::test]
    async fn left_stays_in_the_conversation_when_the_composer_has_text() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("draft");

        dispatch(&mut ui, key(KeyCode::Left), &harness).await;

        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(ui.conversation.input.lines(), &["draft"]);
    }

    #[tokio::test]
    async fn up_and_down_follow_the_grouped_thread_order() {
        let first_dir = std::path::PathBuf::from("work/first");
        let second_dir = std::path::PathBuf::from("work/second");
        let first = HarnessThread {
            id: "first-1".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("First one".to_owned()),
            preview: String::new(),
            working_dir: Some(first_dir.clone()),
            model: None,
            reasoning_effort: None,
        };
        let second = HarnessThread {
            id: "second".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("Second directory".to_owned()),
            preview: String::new(),
            working_dir: Some(second_dir.clone()),
            model: None,
            reasoning_effort: None,
        };
        let first_again = HarnessThread {
            id: "first-2".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("First two".to_owned()),
            preview: String::new(),
            working_dir: Some(first_dir),
            model: None,
            reasoning_effort: None,
        };
        let harness = TestHarness {
            listed_threads: Some(vec![first, second, first_again]),
            ..TestHarness::default()
        };
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        ui.refresh_threads(&harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "first-1");

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "first-2");
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "second");
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "second"
        );
        assert_eq!(
            &*harness.loaded_threads.lock().unwrap(),
            &[(second_dir, "second".to_owned())]
        );
    }

    #[tokio::test]
    async fn creating_a_thread_opens_a_new_empty_conversation() {
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        let harness = TestHarness::default();
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;

        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(ui.app.threads().items, [test_thread()]);
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "thread-1"
        );
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );

        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["n"]);
    }

    #[tokio::test]
    async fn worktree_threads_show_the_source_directory_and_conversation_marker() {
        use ratatui::{Terminal, backend::TestBackend};

        let repository = git_repository();
        let repository_dir = repository.path().canonicalize().unwrap();
        let working_dir = repository_dir.join("src");
        let mut ui = Tui::new(working_dir.clone(), test_harnesses(), Config::default());
        let harness = TestHarness::default();
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;

        let thread = ui
            .app
            .conversation()
            .focused_session()
            .unwrap()
            .current_thread
            .as_ref()
            .unwrap();
        let worktree_dir = thread.working_dir.as_ref().unwrap();
        assert!(worktree_dir.starts_with(repository_dir.join(".git/t2code/worktrees")));

        let mut terminal = Terminal::new(TestBackend::new(140, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(&working_dir.display().to_string()));
        assert!(text.contains("In worktree"));
        assert!(!text.contains(".git/t2code/worktrees"));

        ui.screen = Screen::Threads;
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let rows = (0..12)
            .map(|y| {
                (0..140)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(rows[1], working_dir.display().to_string());
        assert!(rows[2].contains("Test thread"));
        assert!(!rows.join(" ").contains(".git/t2code/worktrees"));
    }

    #[tokio::test]
    async fn new_thread_is_visible_and_interactive_while_the_backend_listing_is_pending() {
        use futures_util::FutureExt;
        use ratatui::{Terminal, backend::TestBackend};
        use std::sync::Arc;
        use tokio::sync::Semaphore;

        let list_gate = Arc::new(Semaphore::new(0));
        let created = HarnessThread {
            id: "new-thread".to_owned(),
            name: None,
            preview: String::new(),
            ..test_thread()
        };
        let harness = TestHarness {
            created_thread: Some(created),
            listed_threads: Some(vec![test_thread()]),
            list_gate: Some(list_gate.clone()),
            ..TestHarness::default()
        };
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![test_thread()])));
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        ui.run_thread_action(threads::ThreadAction::Create, &harness)
            .await;
        let session_id = ui.app.conversation().focused_id().unwrap();
        ui.conversation.input.insert_str("first message");
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        // Returning must complete before the backend is allowed to answer.
        dispatch(&mut ui, key(KeyCode::Left), &harness)
            .now_or_never()
            .expect("returning waited for the backend");
        assert_eq!(ui.screen, Screen::Threads);
        assert!(ui.threads.refresh_requested);
        assert_eq!(ui.selected_thread().unwrap().id, "new-thread");
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("Untitled"));
        assert!(!text.contains("first message"));

        let mut refresh = Box::pin(load_threads(ui.app.working_dir().to_path_buf(), &harness));
        assert!(refresh.as_mut().now_or_never().is_none());
        ui.apply_session_run_update(t2code_app::conversation::RunUpdate {
            session_id,
            event: Some(RunEvent::ThreadIdChanged("saved-thread".to_owned())),
        });
        assert_eq!(ui.selected_thread().unwrap().id, "saved-thread");
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "thread-1");

        list_gate.add_permits(1);
        ui.apply_thread_refresh_results(refresh.await);
        assert_eq!(ui.selected_thread().unwrap().id, "thread-1");
        assert_eq!(ui.app.threads().items.len(), 2);
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.app.conversation().focused_id(), Some(session_id));
        assert!(harness.loaded_threads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn escape_cancels_an_active_run_then_returns_to_threads_when_idle() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, receiver) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        let session = focused_session_mut(&mut ui.app).expect("thread is open");
        session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
            receiver,
            cmd_tx,
            CancellationToken::new(),
        ));
        ui.apply_run_update(Some(RunEvent::Activity {
            item_id: "tool-1".into(),
            activity: AgentActivity {
                status: Some(ActivityStatus::Running),
                kind: AgentActivityKind::CommandExecution {
                    command: "cargo test".to_owned(),
                    display_command: None,
                    output: None,
                    exit_code: None,
                },
            },
        }));

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(matches!(
            commands.try_recv(),
            Ok(SessionCommand::CancelTurn)
        ));
        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .status,
            Some(t2code_harness::AgentStatus::Cancelling)
        );

        ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Cancelled)));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
        assert_eq!(ui.app.threads().items.len(), 1);
        assert!(ui.selected_thread().unwrap().same_thread(&test_thread()));
        assert!(ui.selected_thread().unwrap().updated_at.is_some());

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
    }

    #[tokio::test]
    async fn escape_requests_background_cancellation_and_stays_in_conversation() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, receiver) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
            receiver,
            cmd_tx,
            CancellationToken::new(),
        ));
        let mut activity = AgentActivity {
            status: Some(ActivityStatus::Running),
            kind: AgentActivityKind::CommandExecution {
                command: "cargo test".to_owned(),
                display_command: None,
                output: None,
                exit_code: None,
            },
        };
        ui.apply_run_update(Some(RunEvent::Activity {
            item_id: "tool-1".into(),
            activity: activity.clone(),
        }));
        ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Succeeded)));

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(matches!(
            commands.try_recv(),
            Ok(SessionCommand::CancelTurn)
        ));
        assert_eq!(ui.screen, Screen::Conversation);

        activity.status = Some(ActivityStatus::Failed);
        ui.apply_run_update(Some(RunEvent::Activity {
            item_id: "tool-1".into(),
            activity,
        }));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
    }

    #[tokio::test]
    async fn quit_is_global_and_shutdown_cancels_the_active_run() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(
            ui.handle_terminal_event(quit.clone(), &harness)
                .await
                .is_continue()
        );
        dispatch(&mut ui, Event::Paste("ignored".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);

        ui.app
            .open_loaded_thread(test_thread(), t2code_harness::LoadedThread::default());
        ui.screen = Screen::Conversation;
        let (events, receiver) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                shutdown.clone(),
            ));
        }
        let producer = tokio::spawn(async move {
            let mut saw_cancel = false;
            while let Some(command) = commands.recv().await {
                match command {
                    SessionCommand::CancelTurn => {
                        saw_cancel = true;
                        events
                            .send(RunEvent::Finished(RunOutcome::Cancelled))
                            .await
                            .unwrap();
                    }
                    SessionCommand::Close { done } => {
                        let _ = done.send(());
                        break;
                    }
                    _ => {}
                }
            }
            saw_cancel
        });

        assert!(
            ui.handle_terminal_event(quit.clone(), &harness)
                .await
                .is_continue()
        );
        assert!(!shutdown.is_cancelled());
        assert!(ui.handle_terminal_event(quit, &harness).await.is_quit());
        ui.app.shutdown(&harness).await;
        assert!(producer.await.unwrap());
        assert!(shutdown.is_cancelled());
        assert!(
            !ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .session
                .is_connected()
        );
    }

    #[tokio::test]
    async fn quit_confirmation_resets_on_other_input_and_expiry() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        dispatch(&mut ui, quit.clone(), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('x')), &harness).await;
        assert!(ui.quit_deadline.is_none());
        assert_eq!(ui.conversation.input.lines(), &["x"]);
        dispatch(&mut ui, quit.clone(), &harness).await;
        ui.quit_deadline = Some(Instant::now() - Duration::from_millis(1));
        dispatch(&mut ui, quit.clone(), &harness).await;
        assert!(ui.quit_deadline.unwrap() > Instant::now());
        let repeat = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Repeat,
        ));
        dispatch(&mut ui, repeat, &harness).await;
        assert!(ui.handle_terminal_event(quit, &harness).await.is_quit());
    }

    #[tokio::test]
    async fn quit_toast_overlays_without_hiding_progress_on_both_screens() {
        use ratatui::{Terminal, backend::TestBackend, style::Color};
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app).unwrap().status =
            Some(t2code_harness::AgentStatus::Working);
        threads_mut(&mut ui.app).active_operation =
            Some(t2code_app::threads::ThreadOperation::Loading);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        for screen in [Screen::Conversation, Screen::Threads] {
            ui.screen = screen;
            ui.quit_deadline = None;
            dispatch(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                &harness,
            )
            .await;
            terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
            let buffer = terminal.backend().buffer();
            let row = |y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            let full = (0..12).map(row).collect::<Vec<_>>().join("\n");
            assert!(full.contains("Press Ctrl+C again to quit 🮈"));
            assert_eq!(buffer[(79, 0)].symbol(), "🮈");
            assert_eq!(buffer[(79, 0)].fg, Color::Yellow);
            let progress_text = if screen == Screen::Conversation {
                "Working"
            } else {
                "Loading threads"
            };
            if screen == Screen::Conversation {
                assert!(full.contains(progress_text));
            } else {
                assert!(!full.contains(progress_text));
            }

            dispatch(&mut ui, key(KeyCode::Up), &harness).await;
            terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(!text.contains("Press Ctrl+C again to quit"));
            assert!(text.contains(progress_text));
        }
    }

    #[tokio::test]
    async fn esc_dismisses_toasts_before_leaving_conversation_and_after_cancelling_runs() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.toasts.error("Image paste failed: no image");

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Conversation);
        assert!(ui.toasts.items().is_empty());

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);

        ui.toasts.error("Could not load threads");
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(ui.toasts.items().is_empty());
    }

    #[tokio::test]
    async fn q_quits_from_the_threads_menu_only() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()));

        assert!(
            ui.handle_terminal_event(quit.clone(), &harness)
                .await
                .is_quit()
        );

        ui.app
            .open_loaded_thread(test_thread(), t2code_harness::LoadedThread::default());
        ui.screen = Screen::Conversation;
        assert!(ui.handle_terminal_event(quit, &harness).await.is_continue());
    }

    #[tokio::test]
    async fn transcript_updates_preserve_the_visible_history_until_scrolled_to_bottom() {
        use ratatui::{Terminal, backend::TestBackend};

        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("draft");
        ui.conversation.full_activity_details = true;
        for index in 0..20 {
            apply_run_event(
                &mut ui,
                RunEvent::AssistantTextDelta {
                    item_id: format!("assistant-{index}").into(),
                    delta: format!("History line {index}"),
                },
            );
        }
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut render_rows = |ui: &mut Tui| {
            terminal.draw(|frame| draw(frame, ui)).unwrap();
            let buffer = terminal.backend().buffer();
            (0..12)
                .map(|y| (0..60).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let bottom_rows = render_rows(&mut ui);
        dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
        let history_rows = render_rows(&mut ui);
        assert_ne!(history_rows[0], bottom_rows[0]);

        apply_run_event(
            &mut ui,
            RunEvent::Activity {
                item_id: "tool-1".into(),
                activity: AgentActivity {
                    status: Some(ActivityStatus::Running),
                    kind: AgentActivityKind::CommandExecution {
                        command: "cargo test".to_owned(),
                        display_command: None,
                        output: None,
                        exit_code: None,
                    },
                },
            },
        );
        assert_eq!(render_rows(&mut ui), history_rows);

        apply_run_event(
            &mut ui,
            RunEvent::AssistantTextDelta {
                item_id: "after-activity".into(),
                delta: "Latest reply".to_owned(),
            },
        );
        assert_eq!(render_rows(&mut ui), history_rows);
        assert_eq!(ui.conversation.input.lines(), &["draft"]);
        assert!(ui.conversation.full_activity_details);

        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert!(ui.conversation.history_scroll > 0);
        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 0);
        assert!(
            render_rows(&mut ui)
                .iter()
                .any(|row| row.contains("Latest reply"))
        );

        apply_run_event(
            &mut ui,
            RunEvent::AssistantTextDelta {
                item_id: "following-output".into(),
                delta: "Next reply".to_owned(),
            },
        );
        assert!(
            render_rows(&mut ui)
                .iter()
                .any(|row| row.contains("Next reply"))
        );
    }

    #[tokio::test]
    async fn tui_open_thread_action_attaches_active_turn() {
        let harness = TestHarness {
            loaded_thread_active_turn: true,
            ..Default::default()
        };
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.run_thread_action(threads::ThreadAction::Open(test_thread()), &harness)
            .await;

        assert_eq!(ui.screen, Screen::Conversation);
        let session = ui
            .app
            .conversation()
            .focused_session()
            .expect("thread is open");
        assert!(session.has_active_turn());
        assert_eq!(session.status, Some(t2code_harness::AgentStatus::Working));
    }

    #[tokio::test]
    async fn event_loop_forwards_harness_subscription_events() {
        use futures_util::stream;
        use ratatui::{Terminal, backend::TestBackend};
        use std::sync::Mutex;

        let (event_tx, event_rx) = mpsc::channel(4);
        let mut pushed = test_thread();
        pushed.id = "pushed-1".to_owned();
        pushed.name = Some("Server pushed".to_owned());
        event_tx
            .send(HarnessEvent::ThreadUpdated(pushed.clone()))
            .await
            .unwrap();
        drop(event_tx);

        let harness = TestHarness {
            event_rx: Mutex::new(Some(event_rx)),
            ..Default::default()
        };
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let quit_key = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        // Yield once so the harness event is processed before quitting.
        let inputs = stream::unfold(0u8, move |step| {
            let quit_key = quit_key.clone();
            async move {
                match step {
                    0 => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Some((Ok(quit_key), 1))
                    }
                    _ => None,
                }
            }
        });
        let mut inputs = Box::pin(inputs);

        run_event_loop(&mut ui, &mut terminal, &harness, &mut inputs, false, None)
            .await
            .unwrap();

        assert!(
            ui.app
                .threads()
                .items()
                .iter()
                .any(|item| item.id == "pushed-1" && item.title() == "Server pushed")
        );
    }

    #[tokio::test]
    async fn paste_is_ignored_while_conversation_popups_or_quit_confirm_are_open() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.clipboard_image_loader = |_| panic!("popup must block clipboard access");

        ui.conversation.context_open = true;
        assert_eq!(ui.mode(), Mode::ContextUsage);
        dispatch(&mut ui, Event::Paste("leaked".to_owned()), &harness).await;
        dispatch(&mut ui, Event::Paste(String::new()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert!(ui.conversation.pending_images.is_empty());
        assert!(ui.toasts.is_empty());
        ui.conversation.context_open = false;

        ui.conversation
            .permissions
            .open(ui.app.focused_permission_mode());
        assert_eq!(ui.mode(), Mode::PermissionPicker);
        dispatch(&mut ui, Event::Paste("leaked".to_owned()), &harness).await;
        dispatch(&mut ui, Event::Paste(String::new()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert!(ui.conversation.pending_images.is_empty());
        assert!(ui.toasts.is_empty());
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;

        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        dispatch(&mut ui, quit.clone(), &harness).await;
        assert_eq!(ui.mode(), Mode::QuitConfirm);
        dispatch(&mut ui, Event::Paste("leaked".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert!(ui.quit_deadline.is_none());

        dispatch(&mut ui, quit, &harness).await;
        assert_eq!(ui.mode(), Mode::QuitConfirm);
        dispatch(&mut ui, Event::Paste(String::new()), &harness).await;
        assert!(ui.conversation.pending_images.is_empty());
        assert!(ui.toasts.is_empty());
        assert!(ui.quit_deadline.is_none());

        assert_eq!(ui.mode(), Mode::Conversation);
        dispatch(&mut ui, Event::Paste("accepted".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["accepted"]);
    }

    #[tokio::test]
    async fn paste_routes_to_elicitation_and_picker_without_leaking_to_composer() {
        use t2code_harness::{
            ElicitationAction, ElicitationField, ElicitationFieldKind, ElicitationForm,
            ElicitationMode, ElicitationRequest, ElicitationValue, HarnessModel, ModelCatalog,
            ModelSettings,
        };

        let catalog = ModelCatalog {
            models: vec![
                HarnessModel {
                    id: "alpha".to_owned(),
                    display_name: "Alpha".to_owned(),
                    reasoning_efforts: Vec::new(),
                    default_reasoning_effort: None,
                },
                HarnessModel {
                    id: "beta".to_owned(),
                    display_name: "Beta".to_owned(),
                    reasoning_efforts: Vec::new(),
                    default_reasoning_effort: None,
                },
            ],
            default_settings: ModelSettings {
                model: Some("alpha".to_owned()),
                reasoning_effort: None,
            },
        };
        let harness = TestHarness {
            model_catalog: Some(catalog.clone()),
            ..TestHarness::default()
        };
        let mut ui = conversation_ui();
        let (_events, receiver) = mpsc::channel(4);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
            receiver,
            cmd_tx,
            CancellationToken::new(),
        ));

        ui.apply_run_update(Some(RunEvent::ElicitationRequired(ElicitationRequest {
            id: "elicitation-1".to_owned(),
            blocks_turn: true,
            message: "Enter value".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                custom_answers: Default::default(),
                title: None,
                description: None,
                fields: vec![ElicitationField {
                    name: "answer".to_owned(),
                    title: None,
                    description: None,
                    required: false,
                    kind: ElicitationFieldKind::Text {
                        default: None,
                        min_length: None,
                        max_length: None,
                        pattern: None,
                        format: None,
                        secret: false,
                    },
                }],
            }),
        })));
        assert_eq!(ui.mode(), Mode::Elicitation);
        dispatch(&mut ui, Event::Paste("pasted-answer".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        let Ok(SessionCommand::Elicitation(response)) = commands.try_recv() else {
            panic!("expected Elicitation command");
        };
        assert_eq!(
            response.action,
            ElicitationAction::Accept(
                [(
                    "answer".to_owned(),
                    ElicitationValue::String("pasted-answer".into())
                )]
                .into_iter()
                .collect()
            )
        );

        ui.threads.models.open(
            Some(&HarnessId::from("test")),
            ui.app.focused_model_settings(),
            threads::models::ModelPickerTarget::CurrentThread {
                harness_id: HarnessId::from("test"),
                current_model: Some("alpha".to_owned()),
            },
        );
        ui.threads.models.apply_catalogs(
            vec![HarnessCatalogResult {
                harness_id: HarnessId::from("test"),
                harness_name: "Test".to_owned(),
                result: Ok(catalog),
            }],
            &mut ui.app,
        );
        assert_eq!(ui.mode(), Mode::Picker);
        dispatch(&mut ui, key(KeyCode::Char('/')), &harness).await;
        dispatch(&mut ui, Event::Paste("beta".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            ui.app.focused_model_settings().model.as_deref(),
            Some("beta")
        );
    }
}
