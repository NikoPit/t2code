mod conversation;
mod footer;
mod markdown;
mod selection;
mod status;
mod threads;
mod wrapping;

#[cfg(test)]
mod test_support;

use std::{collections::VecDeque, ops::ControlFlow, path::PathBuf, time::Duration};

use anyhow::Result;
use base64::{Engine, prelude::BASE64_STANDARD};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
};
use futures_util::{StreamExt, future::join_all};
use ratatui::DefaultTerminal;
use ratatui_image::picker::{Picker, ProtocolType};
use tokio::time::{Instant, MissedTickBehavior};

use conversation::{ConversationLocation, ConversationView};
use t2code_app::{App, Config, threads::HarnessThreadListResult};
use t2code_harness::{HarnessId, HarnessSet, RunEvent};
use threads::{ThreadListView, models::HarnessCatalogResult};

const QUIT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(2);

const THREAD_LOAD_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Threads,
    Conversation,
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
    conversation: ConversationView,
    image_picker: Option<Picker>,
    spinner_frame: usize,
    quit_deadline: Option<Instant>,
}

impl Tui {
    fn new(working_dir: PathBuf, harnesses: Vec<HarnessDescriptor>, config: Config) -> Self {
        Self {
            app: App::new(working_dir, config),
            screen: Screen::Threads,
            harnesses,
            threads: ThreadListView::default(),
            conversation: ConversationView::default(),
            image_picker: None,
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

    fn default_harness_name(&self) -> &str {
        self.harnesses
            .first()
            .map(|descriptor| descriptor.display_name.as_str())
            .unwrap_or("Unknown")
    }

    fn harness_display_name(&self, harness_id: &HarnessId) -> &str {
        self.harnesses
            .iter()
            .find(|descriptor| descriptor.id == *harness_id)
            .map(|descriptor| descriptor.display_name.as_str())
            .unwrap_or_else(|| self.default_harness_name())
    }

    fn spinner_active(&self) -> bool {
        match self.screen {
            Screen::Threads => self
                .app
                .threads()
                .status()
                .as_ref()
                .is_some_and(|status| status.show_spinner()),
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

    fn confirm_quit(&mut self) -> ControlFlow<()> {
        let now = Instant::now();
        if self.quit_deadline.is_some_and(|deadline| now < deadline) {
            return ControlFlow::Break(());
        }
        self.quit_deadline = Some(now + QUIT_CONFIRMATION_TIMEOUT);
        ControlFlow::Continue(())
    }

    async fn handle_terminal_event(
        &mut self,
        event: Event,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> ControlFlow<()> {
        self.reset_quit_on_input(&event);
        if let Event::Key(key) = &event {
            let picker_navigation = self.threads.models.is_open()
                && key.kind == KeyEventKind::Repeat
                && self.threads.models.accepts_repeat(*key);
            if key.kind != KeyEventKind::Press
                && !self.is_thread_action_event(&event)
                && !picker_navigation
            {
                return ControlFlow::Continue(());
            }
            if self.threads.models.is_open()
                && key.code == KeyCode::Char('c')
                && key.modifiers == KeyModifiers::CONTROL
            {
                self.threads.models.handle_event(event, &mut self.app);
                return ControlFlow::Continue(());
            }
            if is_copy_key(key.code, key.modifiers) {
                if self.screen == Screen::Conversation
                    && let Some(text) = self.conversation.selection.borrow().text()
                {
                    self.quit_deadline = None;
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
                    return ControlFlow::Continue(());
                }
                if key.modifiers == KeyModifiers::CONTROL {
                    return self.confirm_quit();
                }
                return ControlFlow::Continue(());
            }
            if self.screen == Screen::Threads
                && !self.threads.models.is_open()
                && key.code == KeyCode::Char('q')
                && key.modifiers.is_empty()
            {
                return ControlFlow::Break(());
            }
        }

        match self.screen {
            Screen::Threads => self.handle_threads_event(event, harnesses).await,
            Screen::Conversation => self.handle_conversation_event(event, harnesses).await,
        }
        ControlFlow::Continue(())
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
        let selection_after_id_change = if let Some(RunEvent::ThreadIdChanged(id)) = &update.event {
            let mut selected = self.selected_thread().cloned();
            if let Some(selected) = &mut selected
                && let Some(current) = self
                    .app
                    .conversation()
                    .session(update.session_id)
                    .and_then(|session| session.current_thread.as_ref())
                && selected.harness_id == current.harness_id
                && selected.id == current.id
                && selected.working_dir == current.working_dir
            {
                selected.id.clone_from(id);
            }
            selected
        } else {
            None
        };
        let focused_session = self.app.conversation().focused_id() == Some(update.session_id);
        let transcript_changed = focused_session
            && matches!(
                &update.event,
                Some(
                    RunEvent::AssistantTextDelta { .. }
                        | RunEvent::AssistantMessage { .. }
                        | RunEvent::Activity { .. }
                        | RunEvent::FollowUpAccepted { .. }
                )
            );
        if transcript_changed {
            self.conversation.invalidate_transcript_cache();
        }
        self.app
            .apply_session_run_update(update.session_id, update.event);
        if self.screen == Screen::Conversation
            && self.app.conversation().focused_id() == Some(update.session_id)
        {
            // Output arriving in the visible conversation counts as viewed.
            // A focused thread can also be hidden behind the threads menu.
            self.app.mark_focused_completion_seen();
        }
        if let Some(selected) = selection_after_id_change {
            self.restore_thread_selection(Some(&selected));
        }
        if self.app.conversation().focused_id() == Some(update.session_id) {
            self.restore_unconfirmed_follow_up();
        }
    }

    fn restore_unconfirmed_follow_up(&mut self) {
        if !self
            .conversation
            .input
            .borrow()
            .lines()
            .iter()
            .all(|line| line.is_empty())
        {
            return;
        }
        let Some(pending) = self.app.take_failed_follow_up() else {
            return;
        };
        self.conversation.input.get_mut().insert_str(&pending.text);
        self.conversation.history_scroll.set(0);
    }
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

fn draw(frame: &mut ratatui::Frame<'_>, ui: &Tui) {
    match ui.screen {
        Screen::Threads => ui.threads.draw(
            frame,
            &ui.app,
            ui.spinner_frame,
            ui.quit_deadline.is_some(),
            &ui.harnesses,
        ),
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
            let harness_name = harness_id
                .map(|id| ui.harness_display_name(id))
                .unwrap_or_else(|| ui.default_harness_name());
            let location = ConversationLocation {
                working_dir: worktree_source.as_deref().unwrap_or(working_dir),
                in_worktree: worktree_source.is_some(),
            };
            ui.conversation.draw(
                frame,
                conversation,
                ui.app.conversation().focused_id().expect("thread is open"),
                location,
                ui.spinner_frame,
                ui.quit_deadline.is_some(),
                harness_name,
                ui.app.focused_model_settings(),
                ui.app
                    .focused_model_settings()
                    .model
                    .as_deref()
                    .and_then(|id| ui.threads.models.display_name(harness_id, id)),
            );
            ui.threads.models.draw(frame);
        }
    }
}

enum RuntimeInput {
    Terminal(Option<std::result::Result<Event, std::io::Error>>),
    ThreadsLoaded(Vec<HarnessThreadListResult>),
    ModelsLoaded(Vec<HarnessCatalogResult>),
    RunUpdate(Option<t2code_app::conversation::RunUpdate>),
    AnimationTick,
    QuitConfirmationExpired,
}

pub async fn run(working_dir: PathBuf, harnesses: impl HarnessSet, config: Config) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let keyboard_enhancement_enabled = matches!(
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
        #[cfg(target_os = "macos")]
        execute!(
            std::io::stdout(),
            crossterm::event::PushKeyboardEnhancementFlags(
                crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
            )
        )?;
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
    #[cfg(target_os = "macos")]
    let _ = execute!(
        std::io::stdout(),
        crossterm::event::PopKeyboardEnhancementFlags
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
    terminal.draw(|frame| draw(frame, &ui))?;
    let mut thread_load = Some(Box::pin(load_threads(
        ui.app.working_dir().to_path_buf(),
        &harnesses,
    )));
    let mut initial_thread_load_pending = true;
    let mut model_load = None;
    let mut input_events = EventStream::new();
    let mut pending_input_events = VecDeque::new();
    let mut spinner_ticks = tokio::time::interval(Duration::from_millis(100));
    spinner_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let result = async {
        loop {
            if ui.threads.models.refresh_requested && model_load.is_none() {
                ui.threads.models.refresh_requested = false;
                model_load = Some(Box::pin(load_models(
                    ui.app.working_dir().to_path_buf(),
                    &harnesses,
                )));
            }
            if let Some(error) = ui.app.take_unread_thread_store_error() {
                ui.app
                    .set_thread_status(Some(t2code_app::threads::ThreadStatus::error(format!(
                        "{error:#}"
                    ))));
            }
            if ui.threads.refresh_requested && thread_load.is_none() {
                ui.threads.refresh_requested = false;
                ui.app.mark_threads_loading();
                thread_load = Some(Box::pin(load_threads(
                    ui.app.working_dir().to_path_buf(),
                    &harnesses,
                )));
            }
            terminal.draw(|frame| draw(frame, &ui))?;

            let event = tokio::select! {
                _ = async {
                    tokio::time::sleep_until(ui.quit_deadline.expect("quit confirmation is pending")).await;
                }, if ui.quit_deadline.is_some() => RuntimeInput::QuitConfirmationExpired,
                input = async {
                    match pending_input_events.pop_front() {
                        Some(event) => Some(Ok(event)),
                        None => input_events.next().await,
                    }
                } => RuntimeInput::Terminal(input),
                result = async { thread_load.as_mut().expect("thread load is pending").await },
                    if thread_load.is_some() => {
                    RuntimeInput::ThreadsLoaded(result)
                },
                result = async { model_load.as_mut().expect("model load is pending").await },
                    if model_load.is_some() => RuntimeInput::ModelsLoaded(result),
                event = ui.app.next_run_event() => RuntimeInput::RunUpdate(event),
                _ = spinner_ticks.tick(), if ui.spinner_active() => RuntimeInput::AnimationTick,
            };

            match event {
                RuntimeInput::ModelsLoaded(results) => {
                    model_load = None;
                    ui.threads.models.apply_catalogs(results, &mut ui.app);
                }
                RuntimeInput::ThreadsLoaded(results) => {
                    initial_thread_load_pending = false;
                    thread_load = None;
                    ui.apply_thread_refresh_results(results);
                }
                RuntimeInput::RunUpdate(Some(update)) => ui.apply_session_run_update(update),
                RuntimeInput::RunUpdate(None) => {}
                RuntimeInput::QuitConfirmationExpired => ui.quit_deadline = None,
                RuntimeInput::AnimationTick => {
                    ui.spinner_frame = ui.spinner_frame.wrapping_add(1);
                }
                RuntimeInput::Terminal(Some(Ok(event))) => {
                    ui.reset_quit_on_input(&event);
                    if initial_thread_load_pending && ui.is_thread_action_event(&event) {
                        continue;
                    }
                    let confirming_delete = matches!(
                        &event,
                        Event::Key(key)
                            if key.kind == KeyEventKind::Press
                                && ui.threads.pending_delete.is_some()
                                && matches!(key.code, KeyCode::Char('y' | 'Y'))
                    );
                    if confirming_delete {
                        thread_load = None;
                    }
                    if ui.is_thread_action_event(&event) {
                        if let Some(action) = ui.thread_action_for_event(&event) {
                            if !ui
                                .execute_thread_action(
                                    action,
                                    &harnesses,
                                    terminal,
                                    &mut input_events,
                                    &mut pending_input_events,
                                )
                                .await?
                            {
                                break;
                            }
                        }
                    } else if ui.handle_terminal_event(event, &harnesses).await.is_break() {
                        break;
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
    .await;

    ui.app.shutdown().await;
    result
}

async fn load_threads(
    working_dir: PathBuf,
    harnesses: &(impl HarnessSet + ?Sized),
) -> Vec<HarnessThreadListResult> {
    join_all(harnesses.harnesses().into_iter().map(|harness| {
        let working_dir = working_dir.clone();
        async move {
            let harness_id = HarnessId::from(harness.id());
            let display_name = harness.display_name().to_owned();
            let result =
                tokio::time::timeout(THREAD_LOAD_TIMEOUT, harness.list_threads(&working_dir))
                    .await
                    .unwrap_or_else(|_| {
                        Err(anyhow::anyhow!(
                            "thread listing timed out after {} seconds",
                            THREAD_LOAD_TIMEOUT.as_secs()
                        ))
                    })
                    .map(|mut threads| {
                        for thread in &mut threads {
                            thread.harness_id = harness_id.clone();
                        }
                        threads
                    });
            HarnessThreadListResult {
                harness_id,
                display_name,
                result,
            }
        }
    }))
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
        ActivityStatus, AgentActivity, AgentActivityKind, HarnessThread, RunHandle, RunOutcome,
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
        terminal.draw(|frame| draw(frame, &ui)).unwrap();

        apply_run_event(
            &mut ui,
            RunEvent::AssistantTextDelta {
                item_id: "answer".into(),
                delta: "New answer".to_owned(),
            },
        );
        terminal.draw(|frame| draw(frame, &ui)).unwrap();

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
        terminal.draw(|frame| draw(frame, &ui)).unwrap();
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
        assert!(!ui.conversation.selection.borrow().active());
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

    #[tokio::test]
    async fn reopening_a_running_thread_reuses_its_session_without_loading_history() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let session_id = ui.app.conversation().focused_id().unwrap();
        let (events, receiver) = mpsc::channel(4);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _) = mpsc::channel(1);
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));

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
                .active_run
                .is_some()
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
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _) = mpsc::channel(1);
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));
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
                .active_run
                .is_some()
        );
    }

    #[tokio::test]
    async fn left_stays_in_the_conversation_when_the_composer_has_text() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.input.get_mut().insert_str("draft");

        dispatch(&mut ui, key(KeyCode::Left), &harness).await;

        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(ui.conversation.input.borrow().lines(), &["draft"]);
    }

    #[tokio::test]
    async fn up_and_down_follow_the_grouped_thread_order() {
        let first_dir = std::path::PathBuf::from("work/first");
        let second_dir = std::path::PathBuf::from("work/second");
        let first = HarnessThread {
            id: "first-1".to_owned(),
            harness_id: HarnessId::from("test"),
            name: Some("First one".to_owned()),
            preview: String::new(),
            working_dir: Some(first_dir.clone()),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        };
        let second = HarnessThread {
            id: "second".to_owned(),
            harness_id: HarnessId::from("test"),
            name: Some("Second directory".to_owned()),
            preview: String::new(),
            working_dir: Some(second_dir.clone()),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        };
        let first_again = HarnessThread {
            id: "first-2".to_owned(),
            harness_id: HarnessId::from("test"),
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
        assert_eq!(ui.app.threads().items[0].id, "first-1");
        assert_eq!(ui.app.threads().items[1].id, "first-2");
        assert_eq!(ui.app.threads().items[2].id, "second");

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
        assert_eq!(ui.conversation.input.borrow().lines(), &["n"]);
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
        terminal.draw(|frame| draw(frame, &ui)).unwrap();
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
        terminal.draw(|frame| draw(frame, &ui)).unwrap();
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
        use futures_util::{FutureExt, stream};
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
        ui.execute_thread_action(
            threads::ThreadAction::Create,
            &harness,
            &mut terminal,
            &mut stream::pending(),
            &mut VecDeque::new(),
        )
        .await
        .unwrap();
        let session_id = ui.app.conversation().focused_id().unwrap();
        ui.conversation.input.get_mut().insert_str("first message");
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        // Returning must complete before the backend is allowed to answer.
        dispatch(&mut ui, key(KeyCode::Left), &harness)
            .now_or_never()
            .expect("returning waited for the backend");
        assert_eq!(ui.screen, Screen::Threads);
        assert!(ui.threads.refresh_requested);
        assert_eq!(ui.selected_thread().unwrap().id, "new-thread");
        terminal.draw(|frame| draw(frame, &ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("first message"));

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
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            cancel.clone(),
            approvals,
            follow_ups,
        ));

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(cancel.is_cancelled());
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
        assert_eq!(ui.app.threads().items, vec![test_thread()]);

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
        assert_eq!(ui.conversation.input.borrow().lines(), &[""]);

        ui.app.open_loaded_thread(test_thread(), Vec::new());
        ui.screen = Screen::Conversation;
        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            cancel.clone(),
            approvals,
            follow_ups,
        ));
        let run_cancel = cancel.clone();
        let producer = tokio::spawn(async move {
            run_cancel.cancelled().await;
            events
                .send(RunEvent::Finished(RunOutcome::Cancelled))
                .await
                .unwrap();
        });

        assert!(
            ui.handle_terminal_event(quit.clone(), &harness)
                .await
                .is_continue()
        );
        assert!(!cancel.is_cancelled());
        assert!(ui.handle_terminal_event(quit, &harness).await.is_break());
        ui.app.shutdown().await;
        producer.await.unwrap();
        assert!(cancel.is_cancelled());
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .active_run
                .is_none()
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
        assert_eq!(ui.conversation.input.borrow().lines(), &["x"]);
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
        assert!(ui.handle_terminal_event(quit, &harness).await.is_break());
    }

    #[tokio::test]
    async fn quit_hint_replaces_status_and_restores_it_on_both_screens() {
        use ratatui::{Terminal, backend::TestBackend, style::Color};
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app).unwrap().status =
            Some(t2code_harness::AgentStatus::Working);
        threads_mut(&mut ui.app).status =
            Some(t2code_app::threads::ThreadStatus::info("Loading threads"));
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
            terminal.draw(|frame| draw(frame, &ui)).unwrap();
            let buffer = terminal.backend().buffer();
            let row = |y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            let hint_y = if screen == Screen::Conversation {
                7
            } else {
                10
            };
            assert!(row(hint_y).starts_with("Press Ctrl+C again to quit"));
            assert_eq!(buffer[(0, hint_y)].fg, Color::Yellow);
            let status_text = if screen == Screen::Conversation {
                "Working"
            } else {
                "Loading threads"
            };
            assert!(!(0..12).any(|y| row(y).contains(status_text)));
            dispatch(&mut ui, key(KeyCode::Up), &harness).await;
            terminal.draw(|frame| draw(frame, &ui)).unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(!text.contains("Press Ctrl+C again to quit"));
            let buffer = terminal.backend().buffer();
            let restored_status = (0..80)
                .map(|x| buffer[(x, hint_y)].symbol())
                .collect::<String>();
            assert!(restored_status.contains(status_text));
        }
    }

    #[tokio::test]
    async fn q_quits_from_the_threads_menu_only() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), Config::default());
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()));

        assert!(
            ui.handle_terminal_event(quit.clone(), &harness)
                .await
                .is_break()
        );

        ui.app.open_loaded_thread(test_thread(), Vec::new());
        ui.screen = Screen::Conversation;
        assert!(ui.handle_terminal_event(quit, &harness).await.is_continue());
    }

    #[tokio::test]
    async fn transcript_updates_preserve_the_visible_history_until_scrolled_to_bottom() {
        use ratatui::{Terminal, backend::TestBackend};

        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.input.get_mut().insert_str("draft");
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
        let mut render_rows = |ui: &Tui| {
            terminal.draw(|frame| draw(frame, ui)).unwrap();
            let buffer = terminal.backend().buffer();
            (0..12)
                .map(|y| (0..60).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let bottom_rows = render_rows(&ui);
        dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
        let history_rows = render_rows(&ui);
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
        assert_eq!(render_rows(&ui), history_rows);

        apply_run_event(
            &mut ui,
            RunEvent::AssistantTextDelta {
                item_id: "after-activity".into(),
                delta: "Latest reply".to_owned(),
            },
        );
        assert_eq!(render_rows(&ui), history_rows);
        assert_eq!(ui.conversation.input.borrow().lines(), &["draft"]);
        assert!(ui.conversation.full_activity_details);

        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert!(ui.conversation.history_scroll.get() > 0);
        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert_eq!(ui.conversation.history_scroll.get(), 0);
        assert!(
            render_rows(&ui)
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
            render_rows(&ui)
                .iter()
                .any(|row| row.contains("Next reply"))
        );
    }
}
