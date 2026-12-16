mod conversation;
mod effects;
mod footer;
mod keys;
mod loading;
mod markdown;
mod overlay;
mod selection;
mod threads;
mod toast;
mod wrapping;

#[cfg(test)]
mod test_support;

use std::{
    collections::VecDeque,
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
use futures_util::{Stream, StreamExt, future::join_all};
use ratatui::{DefaultTerminal, Terminal, backend::Backend, layout::Rect};
use ratatui_image::picker::{Picker, ProtocolType};
use tokio::time::{Instant, MissedTickBehavior};

use conversation::{
    ClipboardImageLoader, ConversationLocation, ConversationView, load_clipboard_image,
};
use effects::{Effect, InputContext, Slots, WorkOutcome};
use keys::{Binding, Key};
use t2code_app::{App, Config, threads::HarnessThreadListResult};
use t2code_harness::{HarnessId, HarnessSet, RunEvent};
use threads::{ThreadListView, models::HarnessCatalogResult};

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

/// The keys that act on the whole app rather than on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppIntent {
    /// Leaves the app.
    Quit,
    /// Asks for the second Ctrl+C that quits.
    ArmQuit,
    /// The copy shortcut with nothing to copy. It belongs to the app, so the screen below does
    /// not type it.
    Ignore,
}

/// The state an app-wide binding depends on.
struct AppContext {
    screen: Screen,
}

/// Whether quitting from the keys that only make sense outside a conversation.
fn on_menu_screen(context: &AppContext) -> bool {
    context.screen != Screen::Conversation
}

/// The app-wide keys, resolved after the screen's own bindings.
const APP_BINDINGS: &[Binding<AppIntent, AppContext>] = &[
    // Copying the transcript selection is a conversation binding, so the copy shortcut only
    // reaches this table when there is nothing to copy.
    Binding::new(
        Key::Exact(KeyCode::Char('c'), KeyModifiers::CONTROL),
        AppIntent::ArmQuit,
    ),
    Binding::new(
        Key::Exact(KeyCode::Char('c'), KeyModifiers::SUPER),
        AppIntent::Ignore,
    ),
    Binding::new(
        Key::Exact(
            KeyCode::Char('C'),
            KeyModifiers::SUPER.union(KeyModifiers::SHIFT),
        ),
        AppIntent::Ignore,
    ),
    Binding::new(Key::plain(KeyCode::Char('q')), AppIntent::Quit).when(on_menu_screen),
];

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
    // Tests share their temporary working directory and thread ids, so they would read each
    // other's composer content from the state directory.
    if cfg!(test) {
        return None;
    }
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

    /// Writes `text` to the terminal clipboard, wrapped for tmux when it is in use.
    pub(crate) fn copy_to_clipboard(&mut self, text: &str) {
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

    /// Shows a toast when persisting the unread-completion store failed.
    fn report_unread_store_error(&mut self) {
        if let Some(error) = self.app.take_unread_thread_store_error() {
            self.toasts.error(format!("{error:#}"));
        }
    }

    /// Applies `event` and returns the effects the event loop has to perform for it.
    ///
    /// Resolution runs top-down: the popups above the screen, then the screen's own bindings,
    /// then the app-wide keys, then whatever the screen leaves unclaimed.
    fn handle_terminal_event(&mut self, event: Event, context: &InputContext) -> Vec<Effect> {
        self.reset_quit_on_input(&event);
        // A release never acts. A repeat only reaches bindings that opt into it, which
        // `keys::resolve` decides for every table.
        if let Event::Key(key) = &event
            && key.kind == KeyEventKind::Release
        {
            return Vec::new();
        }
        // An open popup owns the input: nothing below it, including the keys that act on the
        // whole app, sees the event.
        if let Some(effects) = self.handle_overlay_event(&event) {
            return effects;
        }
        let mut effects = match self.screen {
            Screen::Loading => match &event {
                Event::Key(key) => self.handle_app_key(*key).unwrap_or_default(),
                _ => Vec::new(),
            },
            Screen::Threads => self.handle_threads_event(event, context),
            Screen::Conversation => self.handle_conversation_event(event),
        };
        if self.screen == Screen::Conversation {
            effects.push(Effect::SaveDraft);
        }
        effects
    }

    /// Applies a key that acts on the whole app rather than on the screen.
    ///
    /// Returns `None` when no such binding claims the key, so the screen below can still see
    /// it as unclaimed.
    fn handle_app_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let intent = keys::resolve(
            APP_BINDINGS,
            key,
            &AppContext {
                screen: self.screen,
            },
        )?;
        Some(match intent {
            AppIntent::Quit => vec![Effect::Quit],
            AppIntent::ArmQuit => {
                self.arm_quit();
                Vec::new()
            }
            AppIntent::Ignore => Vec::new(),
        })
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
        self.report_unread_store_error();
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

pub(crate) fn is_copy_key(code: KeyCode, modifiers: KeyModifiers) -> bool {
    matches!(code, KeyCode::Char('c' | 'C'))
        && (modifiers == KeyModifiers::CONTROL
            || modifiers == KeyModifiers::SUPER
            || modifiers == (KeyModifiers::SUPER.union(KeyModifiers::SHIFT)))
}

/// [`is_copy_key`] for a whole key event, for the tables that declare the copy shortcut.
pub(crate) fn is_copy_event(key: KeyEvent) -> bool {
    is_copy_key(key.code, key.modifiers)
}

fn draw(frame: &mut ratatui::Frame<'_>, ui: &mut Tui) {
    // The screen keeps the top-left corner free for the notification column.
    let has_notification = ui.quit_deadline.is_some() || !ui.toasts.is_empty();
    let reserved_top_left_width = match ui.screen {
        Screen::Loading => {
            loading::draw(frame, ui.spinner_frame);
            0
        }
        Screen::Threads => {
            ui.threads
                .draw(frame, &ui.app, ui.spinner_frame, has_notification);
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
            0
        }
    };
    let area = frame.area();
    ui.toasts.draw(
        frame,
        Rect::new(
            area.x.saturating_add(reserved_top_left_width),
            area.y,
            area.width.saturating_sub(reserved_top_left_width),
            area.height,
        ),
    );
    ui.draw_overlays(frame);
}

enum RuntimeInput {
    Terminal(Option<std::result::Result<Event, std::io::Error>>),
    ThreadsLoaded(WorkOutcome),
    ModelsLoaded(WorkOutcome),
    ThreadActionFinished(WorkOutcome),
    RunUpdate(Option<t2code_app::conversation::RunUpdate>),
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
    let initial_effects = vec![ui.threads.models.request_refresh()];
    let mut input_events = EventStream::new();
    let result = run_event_loop(
        &mut ui,
        terminal,
        &harnesses,
        &mut input_events,
        true,
        initial_effects,
        None,
    )
    .await;
    ui.app.shutdown().await;
    result
}

pub(crate) async fn run_event_loop<'a, B, H, S>(
    ui: &mut Tui,
    terminal: &mut Terminal<B>,
    harnesses: &'a H,
    input_events: &mut S,
    load_initial_threads: bool,
    initial_effects: Vec<Effect>,
    pending_action: Option<threads::actions::PendingThreadAction<'a>>,
) -> Result<()>
where
    B: Backend,
    H: HarnessSet + ?Sized,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mut slots = Slots::default();
    let mut queued = VecDeque::from(initial_effects);
    if load_initial_threads {
        ui.show_loading();
        let working_dir = ui.app.working_dir().to_path_buf();
        slots.threads = Some(Box::pin(async move {
            WorkOutcome::InitialThreads(load_threads(working_dir, harnesses).await)
        }));
    }
    if let Some(action) = pending_action {
        slots.action = Some(Box::pin(async move {
            WorkOutcome::ThreadAction(Box::new(action.await))
        }));
    }
    let mut spinner_ticks = tokio::time::interval(Duration::from_millis(100));
    spinner_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        let quit = effects::perform(ui, std::mem::take(&mut queued), harnesses, &mut slots).await;
        if quit {
            break;
        }

        ui.toasts.prune_expired(Instant::now());
        let toast_deadline = ui.toasts.next_deadline();
        let context = InputContext {
            busy: slots.action.is_some(),
        };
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
            result = async { slots.threads.as_mut().expect("thread load is pending").await },
                if slots.threads.is_some() => {
                RuntimeInput::ThreadsLoaded(result)
            },
            result = async { slots.models.as_mut().expect("model load is pending").await },
                if slots.models.is_some() => RuntimeInput::ModelsLoaded(result),
            outcome = async { slots.action.as_mut().expect("thread action is pending").await },
                if slots.action.is_some() => RuntimeInput::ThreadActionFinished(outcome),
            event = ui.app.next_run_event() => RuntimeInput::RunUpdate(event),
            _ = spinner_ticks.tick(), if ui.spinner_active() => RuntimeInput::AnimationTick,
        };

        match event {
            RuntimeInput::ModelsLoaded(outcome) => {
                slots.models = None;
                ui.finish_work(outcome);
            }
            RuntimeInput::ThreadsLoaded(outcome) => {
                slots.threads = None;
                ui.finish_work(outcome);
            }
            RuntimeInput::ThreadActionFinished(outcome) => {
                slots.action = None;
                ui.finish_work(outcome);
            }
            RuntimeInput::RunUpdate(Some(update)) => ui.apply_session_run_update(update),
            RuntimeInput::RunUpdate(None) => {}
            RuntimeInput::QuitConfirmationExpired => ui.quit_deadline = None,
            RuntimeInput::ToastExpired => ui.toasts.prune_expired(Instant::now()),
            RuntimeInput::AnimationTick => {
                ui.spinner_frame = ui.spinner_frame.wrapping_add(1);
            }
            RuntimeInput::Terminal(Some(Ok(event))) => {
                queued.extend(ui.handle_terminal_event(event, &context));
            }
            RuntimeInput::Terminal(Some(Err(error))) => return Err(error.into()),
            RuntimeInput::Terminal(None) => {
                return Err(anyhow::anyhow!("terminal input stream closed"));
            }
        }
    }
    Ok(())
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
        apply_run_event, conversation_ui, dispatch, dispatch_quit, key, primary_text,
        test_harnesses, test_refresh_results,
    };
    use crossterm::event::KeyEvent;
    use t2code_app::test_support::{focused_session_mut, git_repository, threads_mut};
    use t2code_harness::{
        ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, ApprovalRequest,
        ElicitationAction, ElicitationForm, ElicitationMode, ElicitationRequest, HarnessThread,
        RunOutcome, SessionCommand, SessionHandle,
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
            KeyModifiers::SUPER.union(KeyModifiers::SHIFT)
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
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        };
        let second = HarnessThread {
            id: "second".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("Second directory".to_owned()),
            preview: String::new(),
            working_dir: Some(second_dir.clone()),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        };
        let first_again = HarnessThread {
            id: "first-2".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("First two".to_owned()),
            preview: String::new(),
            working_dir: Some(first_dir),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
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
        let effects = ui.handle_terminal_event(key(KeyCode::Left), &InputContext::default());
        assert_eq!(effects, [Effect::RefreshThreads]);
        assert_eq!(ui.screen, Screen::Threads);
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
        dispatch(&mut ui, quit.clone(), &harness).await;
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

        dispatch(&mut ui, quit.clone(), &harness).await;
        assert!(!shutdown.is_cancelled());
        dispatch_quit(&mut ui, quit, &harness).await;
        ui.app.shutdown().await;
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
        dispatch_quit(&mut ui, quit, &harness).await;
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

        dispatch_quit(&mut ui, quit.clone(), &harness).await;

        ui.app
            .open_loaded_thread(test_thread(), t2code_harness::LoadedThread::default());
        ui.screen = Screen::Conversation;
        dispatch(&mut ui, quit, &harness).await;
    }

    #[tokio::test]
    async fn an_open_confirmation_keeps_q_from_quitting() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        threads_mut(&mut ui.app).active_operation = None;
        threads_mut(&mut ui.app).items.push(test_thread());
        dispatch(&mut ui, key(KeyCode::Char('a')), &harness).await;
        assert!(ui.threads.pending_archive.is_some());

        // The confirmation owns the key, so the global quit binding never runs and nothing
        // is archived behind it.
        assert!(!dispatch_quit(&mut ui, key(KeyCode::Char('q')), &harness).await);
        assert!(ui.threads.pending_archive.is_some());
        assert_eq!(ui.app.threads().items.len(), 1);

        // Once it closes, the same key quits again.
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(ui.threads.pending_archive.is_none());
        assert!(dispatch_quit(&mut ui, key(KeyCode::Char('q')), &harness).await);
    }

    #[tokio::test]
    async fn ctrl_c_dismisses_an_elicitation_instead_of_asking_to_quit() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, receiver) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }
        apply_run_event(
            &mut ui,
            RunEvent::ElicitationRequired(ElicitationRequest {
                id: "elicitation".to_owned(),
                blocks_turn: true,
                message: "Continue?".to_owned(),
                mode: ElicitationMode::Form(ElicitationForm {
                    custom_answers: Default::default(),
                    title: None,
                    description: None,
                    fields: Vec::new(),
                }),
            }),
        );

        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!dispatch_quit(&mut ui, quit, &harness).await);
        assert!(ui.quit_deadline.is_none());
        let Ok(SessionCommand::Elicitation(response)) = commands.try_recv() else {
            panic!("expected Elicitation command");
        };
        assert_eq!(response.id, "elicitation");
        assert!(matches!(response.action, ElicitationAction::Cancel));
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .elicitations
                .is_empty()
        );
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

    #[test]
    fn app_bindings_claim_the_copy_shortcut_and_the_quit_key_per_screen() {
        let menu = AppContext {
            screen: Screen::Threads,
        };
        let conversation = AppContext {
            screen: Screen::Conversation,
        };
        let resolve =
            |key: KeyEvent, context: &AppContext| keys::resolve(APP_BINDINGS, key, context);

        for context in [&menu, &conversation] {
            // The copy shortcut asks to quit when it has nothing to copy.
            for (code, modifiers, expected) in [
                (
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                    AppIntent::ArmQuit,
                ),
                (KeyCode::Char('c'), KeyModifiers::SUPER, AppIntent::Ignore),
                (
                    KeyCode::Char('C'),
                    KeyModifiers::SUPER.union(KeyModifiers::SHIFT),
                    AppIntent::Ignore,
                ),
            ] {
                assert_eq!(
                    resolve(KeyEvent::new(code, modifiers), context),
                    Some(expected),
                    "{code:?} {modifiers:?}"
                );
            }
        }
        let quit = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        assert_eq!(resolve(quit, &menu), Some(AppIntent::Quit));
        assert_eq!(resolve(quit, &conversation), None);
    }

    #[tokio::test]
    async fn escape_resolves_the_popup_the_selection_the_run_the_toasts_then_the_screen() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};
        use t2code_app::conversation::TranscriptEntry;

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
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "selection-test".into(),
                content: t2code_app::conversation::TranscriptContent::System {
                    text: "hello 你好".into(),
                },
            });
        ui.toasts.error("Could not load threads");
        ui.conversation.context_open = true;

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
        assert!(ui.conversation.selection.active());

        // The popup above the screen takes Esc first.
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.conversation.context_open);
        assert!(ui.conversation.selection.active());
        assert!(commands.try_recv().is_err());
        assert_eq!(ui.toasts.items().len(), 1);

        // Then the selection.
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.conversation.selection.active());
        assert!(commands.try_recv().is_err());
        assert_eq!(ui.toasts.items().len(), 1);

        // Then the running turn.
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(matches!(
            commands.try_recv(),
            Ok(SessionCommand::CancelTurn)
        ));
        assert_eq!(ui.toasts.items().len(), 1);
        assert_eq!(ui.screen, Screen::Conversation);

        // Then the notifications.
        ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Cancelled)));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(ui.toasts.is_empty());
        assert_eq!(ui.screen, Screen::Conversation);

        // And only then the screen.
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
    }

    #[tokio::test]
    async fn a_release_never_acts_and_a_repeat_only_reaches_bindings_that_opt_in() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let x = |kind| {
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
                kind,
            ))
        };
        // The composer only takes presses.
        dispatch(&mut ui, x(KeyEventKind::Repeat), &harness).await;
        dispatch(&mut ui, x(KeyEventKind::Release), &harness).await;
        assert!(ui.conversation.input.lines()[0].is_empty());
        dispatch(&mut ui, key(KeyCode::Char('x')), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["x"]);

        // An approval prompt waits for a press as well.
        ui.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval".to_owned(),
            description: "cargo test".to_owned(),
        })));
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            let effects = ui.handle_terminal_event(
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('y'),
                    KeyModifiers::NONE,
                    kind,
                )),
                &InputContext::default(),
            );
            assert!(effects.is_empty(), "{kind:?}");
        }
        let effects = ui.handle_terminal_event(key(KeyCode::Char('y')), &InputContext::default());
        assert!(matches!(
            effects.as_slice(),
            [Effect::RespondToApproval {
                decision: ApprovalDecision::Allow,
                ..
            }]
        ));
    }
}
