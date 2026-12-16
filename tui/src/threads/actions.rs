use std::{future::Future, pin::Pin};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use t2code_app::threads::HarnessThreadListResult;
use t2code_harness::{HarnessSet, HarnessThread, LoadedThread};

use super::super::{
    Screen, Tui,
    effects::{Effect, InputContext},
    keys::{self, Binding, Key},
};
use super::models::ModelPickerTarget;
use super::{ThreadAction, ThreadSearch, displayed_threads};

pub(crate) enum ThreadActionOutcome {
    Created(anyhow::Result<HarnessThread>),
    Opened {
        thread: HarnessThread,
        result: anyhow::Result<LoadedThread>,
    },
    Archived {
        thread: HarnessThread,
        result: anyhow::Result<()>,
    },
}

pub(crate) type PendingThreadAction<'a> = Pin<Box<dyn Future<Output = ThreadActionOutcome> + 'a>>;

/// What a key on the thread menu asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadsIntent {
    /// Opens the selected thread.
    Open,
    /// Creates a thread with the settings the model picker shows.
    Create,
    ToggleWorktrees,
    /// Asks before archiving the selected thread.
    RequestArchive,
    OpenModels,
    StartSearch,
    ToggleShowAll,
    SelectionUp,
    SelectionDown,
    /// Adds the character the key carries to the search query.
    PushSearchChar,
    /// Deletes the last character of the search query.
    PopSearchChar,
    /// Closes the search field, or clears the notifications when it is closed already.
    Cancel,
}

/// The state a thread menu binding depends on.
#[derive(Debug, Clone, Copy, Default)]
struct ThreadsContext {
    /// The search field is open, so keys type into it instead of acting on the menu.
    searching: bool,
    /// A thread is selected, so the keys that act on one have something to act on.
    selected: bool,
    /// A thread action that waits on a harness is running, so no second one may start.
    busy: bool,
}

fn searching(context: &ThreadsContext) -> bool {
    context.searching
}

fn menu(context: &ThreadsContext) -> bool {
    !context.searching
}

/// The search field is open and the entry it would act on exists.
fn opening_from_search(context: &ThreadsContext) -> bool {
    context.searching && context.selected && !context.busy
}

/// The menu itself is showing and the entry it would open exists.
fn opening(context: &ThreadsContext) -> bool {
    !context.searching && context.selected && !context.busy
}

fn creating(context: &ThreadsContext) -> bool {
    !context.searching && !context.busy
}

fn archiving(context: &ThreadsContext) -> bool {
    !context.searching && context.selected
}

/// The thread menu's keys, in priority order.
///
/// The search field comes first: while it is open it takes the letters the menu would use.
/// Holding a key repeats the search field, the keys that move the selection while searching
/// and the keys that open a thread; every other binding waits for a press.
const THREADS_BINDINGS: &[Binding<ThreadsIntent, ThreadsContext>] = &[
    Binding::new(Key::Character, ThreadsIntent::PushSearchChar)
        .when(searching)
        .repeat(),
    Binding::new(Key::plain(KeyCode::Backspace), ThreadsIntent::PopSearchChar)
        .when(searching)
        .repeat(),
    // Ctrl+C closes the search field instead of asking to quit t2code.
    Binding::new(
        Key::Exact(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ThreadsIntent::Cancel,
    )
    .when(searching),
    Binding::new(
        Key::Exact(KeyCode::Char('C'), KeyModifiers::CONTROL),
        ThreadsIntent::Cancel,
    )
    .when(searching),
    Binding::new(Key::plain(KeyCode::Up), ThreadsIntent::SelectionUp)
        .when(searching)
        .repeat(),
    Binding::new(Key::plain(KeyCode::Down), ThreadsIntent::SelectionDown)
        .when(searching)
        .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('p'), KeyModifiers::CONTROL),
        ThreadsIntent::SelectionUp,
    )
    .when(searching)
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('k'), KeyModifiers::CONTROL),
        ThreadsIntent::SelectionUp,
    )
    .when(searching)
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('n'), KeyModifiers::CONTROL),
        ThreadsIntent::SelectionDown,
    )
    .when(searching)
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('j'), KeyModifiers::CONTROL),
        ThreadsIntent::SelectionDown,
    )
    .when(searching)
    .repeat(),
    Binding::new(Key::plain(KeyCode::Enter), ThreadsIntent::Open).when(opening_from_search),
    Binding::new(Key::plain(KeyCode::Enter), ThreadsIntent::Open)
        .when(opening)
        .repeat(),
    Binding::new(Key::plain(KeyCode::Right), ThreadsIntent::Open)
        .when(opening)
        .repeat(),
    Binding::new(Key::plain(KeyCode::Char('l')), ThreadsIntent::Open)
        .when(opening)
        .repeat(),
    Binding::new(Key::plain(KeyCode::Char('n')), ThreadsIntent::Create).when(creating),
    Binding::new(
        Key::plain(KeyCode::Char('w')),
        ThreadsIntent::ToggleWorktrees,
    )
    .when(menu),
    Binding::new(
        Key::plain(KeyCode::Char('a')),
        ThreadsIntent::RequestArchive,
    )
    .when(archiving),
    Binding::new(Key::plain(KeyCode::Char('m')), ThreadsIntent::OpenModels).when(menu),
    Binding::new(Key::plain(KeyCode::Char('/')), ThreadsIntent::StartSearch).when(menu),
    Binding::new(
        Key::Exact(KeyCode::Char('/'), KeyModifiers::SHIFT),
        ThreadsIntent::StartSearch,
    )
    .when(menu),
    Binding::new(Key::plain(KeyCode::Char('f')), ThreadsIntent::ToggleShowAll).when(menu),
    Binding::new(Key::AnyModifiers(KeyCode::Up), ThreadsIntent::SelectionUp).when(menu),
    Binding::new(Key::plain(KeyCode::Char('k')), ThreadsIntent::SelectionUp).when(menu),
    Binding::new(
        Key::AnyModifiers(KeyCode::Down),
        ThreadsIntent::SelectionDown,
    )
    .when(menu),
    Binding::new(Key::plain(KeyCode::Char('j')), ThreadsIntent::SelectionDown).when(menu),
    Binding::new(Key::plain(KeyCode::Esc), ThreadsIntent::Cancel),
];

impl Tui {
    /// The state the thread menu's bindings read.
    fn threads_context(&self, context: &InputContext) -> ThreadsContext {
        ThreadsContext {
            searching: self.threads.is_searching(),
            selected: self.selected_thread().is_some(),
            busy: context.busy,
        }
    }

    /// Applies the intent a key on the thread menu carries and returns the effects the loop
    /// has to perform for it.
    fn apply_threads_intent(&mut self, intent: ThreadsIntent, key: KeyEvent) -> Vec<Effect> {
        match intent {
            ThreadsIntent::Open => self
                .selected_thread()
                .cloned()
                .map(|thread| vec![Effect::ThreadAction(ThreadAction::Open(thread))])
                .unwrap_or_default(),
            ThreadsIntent::Create => vec![Effect::ThreadAction(ThreadAction::Create)],
            ThreadsIntent::ToggleWorktrees => {
                vec![Effect::ThreadAction(ThreadAction::ToggleWorktrees)]
            }
            ThreadsIntent::RequestArchive => self
                .selected_thread()
                .cloned()
                .map(|thread| vec![Effect::ThreadAction(ThreadAction::RequestArchive(thread))])
                .unwrap_or_default(),
            ThreadsIntent::OpenModels => self.threads.models.open(
                self.app.new_thread_harness_id(),
                self.app.new_thread_settings(),
                ModelPickerTarget::NewThread,
            ),
            ThreadsIntent::StartSearch => {
                self.threads.search = Some(ThreadSearch {
                    query: String::new(),
                    previous_selection: self.selected_thread().cloned(),
                });
                Vec::new()
            }
            ThreadsIntent::ToggleShowAll => {
                self.toggle_show_all_threads();
                Vec::new()
            }
            ThreadsIntent::SelectionUp => {
                self.threads.move_selection_up();
                Vec::new()
            }
            ThreadsIntent::SelectionDown => {
                self.threads
                    .move_selection_down(self.displayed_thread_count());
                Vec::new()
            }
            ThreadsIntent::PushSearchChar => {
                if let KeyCode::Char(ch) = key.code {
                    self.edit_thread_search(|query| query.push(ch));
                }
                Vec::new()
            }
            ThreadsIntent::PopSearchChar => {
                self.edit_thread_search(|query| {
                    query.pop();
                });
                Vec::new()
            }
            ThreadsIntent::Cancel => {
                self.cancel_threads();
                Vec::new()
            }
        }
    }

    /// Performs the immediate part of `action` and returns the work that has to wait on a harness.
    pub(crate) async fn start_thread_action<'a, H: HarnessSet + ?Sized>(
        &mut self,
        action: ThreadAction,
        harnesses: &'a H,
    ) -> Option<PendingThreadAction<'a>> {
        match action {
            ThreadAction::ToggleWorktrees => {
                if let Err(error) = self.app.toggle_worktrees() {
                    self.toasts
                        .error(format!("Could not toggle worktrees: {error:#}"));
                }
                None
            }
            ThreadAction::Create => {
                if self.threads.models.loading {
                    return None;
                }
                let future = self.app.prepare_thread_creation(harnesses);
                Some(Box::pin(async move {
                    ThreadActionOutcome::Created(future.await)
                }))
            }
            ThreadAction::Open(thread) => {
                if self.app.prepare_thread_open(&thread) {
                    self.open_conversation();
                    return None;
                }
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir().to_path_buf());
                let harness = harnesses.resolve_harness(Some(&thread.harness_id));
                Some(Box::pin(async move {
                    let result = match harness {
                        Ok(harness) => harness.load_thread(&working_dir, &thread.id).await,
                        Err(error) => Err(error),
                    };
                    ThreadActionOutcome::Opened { thread, result }
                }))
            }
            ThreadAction::RequestArchive(thread) => {
                self.threads.pending_archive = Some(thread);
                None
            }
            ThreadAction::Archive(thread) => {
                self.threads.pending_archive = None;
                let thread = self.app.prepare_thread_archive(&thread).await;
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir().to_path_buf());
                let harness = harnesses.resolve_harness(Some(&thread.harness_id));
                Some(Box::pin(async move {
                    let result = match harness {
                        Ok(harness) => harness.archive_thread(&working_dir, &thread.id).await,
                        Err(error) => Err(error),
                    };
                    ThreadActionOutcome::Archived { thread, result }
                }))
            }
            ThreadAction::CancelArchive => {
                self.threads.pending_archive = None;
                None
            }
        }
    }

    pub(crate) fn finish_thread_action(&mut self, outcome: ThreadActionOutcome) {
        match outcome {
            ThreadActionOutcome::Created(result) => {
                match self.app.apply_thread_creation_result(result) {
                    Ok(()) => self.open_conversation(),
                    Err(error) => self.toasts.error(format!("{error:#}")),
                }
            }
            ThreadActionOutcome::Opened { thread, result } => {
                match self.app.apply_thread_open_result(thread, result) {
                    Ok(()) => self.open_conversation(),
                    Err(error) => self.toasts.error(error.to_string()),
                }
            }
            ThreadActionOutcome::Archived { thread, result } => {
                match self.app.apply_thread_archive_result(&thread, result) {
                    Ok(()) => {
                        self.threads.selected = self
                            .threads
                            .selected
                            .min(self.displayed_thread_count().saturating_sub(1));
                    }
                    Err(error) => self.toasts.error(error.to_string()),
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn run_thread_action(
        &mut self,
        action: ThreadAction,
        harnesses: &(impl HarnessSet + ?Sized),
    ) {
        if let Some(pending) = self.start_thread_action(action, harnesses).await {
            let outcome = pending.await;
            self.finish_thread_action(outcome);
        }
    }

    pub(crate) fn selected_thread(&self) -> Option<&HarnessThread> {
        displayed_threads(&self.app, &self.threads).nth(self.threads.selected)
    }

    fn displayed_thread_count(&self) -> usize {
        displayed_threads(&self.app, &self.threads).count()
    }

    fn toggle_show_all_threads(&mut self) {
        let selected = self.selected_thread().cloned();
        self.threads.show_all = !self.threads.show_all;
        self.restore_thread_selection(selected.as_ref());
    }

    #[cfg(test)]
    pub(crate) async fn refresh_threads(&mut self, harnesses: &(impl HarnessSet + ?Sized)) {
        let selected = self.selected_thread().cloned();
        let outcome = self.app.refresh_threads(harnesses).await;
        if outcome.updated {
            self.restore_thread_selection(selected.as_ref());
        }
        if let Some(error) = outcome.error {
            self.toasts.error(error);
        }
    }

    pub(crate) fn apply_thread_refresh_results(&mut self, results: Vec<HarnessThreadListResult>) {
        let selected = self.selected_thread().cloned();
        let outcome = self.app.apply_thread_refresh_results(results);
        if outcome.updated {
            self.restore_thread_selection(selected.as_ref());
        }
        if let Some(error) = outcome.error {
            self.toasts.error(error);
        }
    }

    pub(crate) fn finish_thread_refresh(
        &mut self,
        results: Vec<HarnessThreadListResult>,
        defer_while_threads_visible: bool,
    ) {
        if self.screen == Screen::Loading {
            self.screen = Screen::Threads;
        }
        if defer_while_threads_visible && self.screen == Screen::Threads {
            self.app.finish_threads_loading();
            self.pending_thread_refresh = Some(results);
            return;
        }
        self.apply_thread_refresh_results(results);
    }

    pub(crate) fn restore_thread_selection(&mut self, selected: Option<&HarnessThread>) {
        self.threads.selected = selected
            .and_then(|selected| {
                displayed_threads(&self.app, &self.threads)
                    .position(|thread| thread.same_thread(selected))
            })
            .unwrap_or_else(|| {
                self.threads
                    .selected
                    .min(self.displayed_thread_count().saturating_sub(1))
            });
    }

    /// Shows the thread menu and asks the loop for a fresh listing.
    pub(crate) fn show_threads(&mut self) -> Vec<Effect> {
        if let Some(results) = self.pending_thread_refresh.take() {
            self.apply_thread_refresh_results(results);
        }
        self.screen = Screen::Threads;
        self.threads.search = None;
        if let Some(current) = self
            .app
            .conversation()
            .focused_session()
            .and_then(|session| session.current_thread.as_ref())
            && let Some(index) = displayed_threads(&self.app, &self.threads)
                .position(|thread| thread.same_thread(current))
        {
            self.threads.selected = index;
        }
        self.app.mark_threads_loading();
        vec![Effect::RefreshThreads]
    }

    fn edit_thread_search(&mut self, edit: impl FnOnce(&mut String)) {
        let selected = self.selected_thread().cloned();
        let search = self
            .threads
            .search
            .as_mut()
            .expect("thread search is active");
        edit(&mut search.query);
        self.threads.selected = 0;
        self.restore_thread_selection(selected.as_ref());
    }

    /// Closes the search field when it is open, and clears the notifications when it is not.
    fn cancel_threads(&mut self) {
        if let Some(search) = self.threads.search.take() {
            self.threads.selected = 0;
            self.restore_thread_selection(search.previous_selection.as_ref());
            return;
        }
        self.toasts.clear();
    }

    /// Applies `event` to the thread menu and returns the effects the loop has to perform.
    pub(crate) fn handle_threads_event(
        &mut self,
        event: Event,
        context: &InputContext,
    ) -> Vec<Effect> {
        match event {
            Event::Key(key) => {
                let context = self.threads_context(context);
                match keys::resolve(THREADS_BINDINGS, key, &context) {
                    Some(intent) => self.apply_threads_intent(intent, key),
                    // The app-wide keys act on the whole app, not on the menu.
                    None => self.handle_app_key(key).unwrap_or_default(),
                }
            }
            Event::Paste(text) if self.threads.is_searching() => {
                self.edit_thread_search(|query| {
                    query.extend(text.chars().filter(|ch| !ch.is_control()))
                });
                Vec::new()
            }
            Event::Mouse(mouse) => {
                for _ in 0..3 {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => self.threads.move_selection_up(),
                        MouseEventKind::ScrollDown => self
                            .threads
                            .move_selection_down(self.displayed_thread_count()),
                        _ => break,
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;

    /// The menu, with a thread to act on.
    fn menu() -> ThreadsContext {
        ThreadsContext {
            searching: false,
            selected: true,
            busy: false,
        }
    }

    /// The open search field, with a match to open.
    fn search() -> ThreadsContext {
        ThreadsContext {
            searching: true,
            selected: true,
            busy: false,
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn resolve(key: KeyEvent, context: &ThreadsContext) -> Option<ThreadsIntent> {
        keys::resolve(THREADS_BINDINGS, key, context)
    }

    #[test]
    fn thread_menu_bindings_resolve_to_their_intents() {
        for (key, context, expected) in [
            (press(KeyCode::Enter), menu(), Some(ThreadsIntent::Open)),
            (press(KeyCode::Right), menu(), Some(ThreadsIntent::Open)),
            (press(KeyCode::Char('l')), menu(), Some(ThreadsIntent::Open)),
            (
                press(KeyCode::Char('n')),
                menu(),
                Some(ThreadsIntent::Create),
            ),
            (
                press(KeyCode::Char('w')),
                menu(),
                Some(ThreadsIntent::ToggleWorktrees),
            ),
            (
                press(KeyCode::Char('a')),
                menu(),
                Some(ThreadsIntent::RequestArchive),
            ),
            (
                press(KeyCode::Char('m')),
                menu(),
                Some(ThreadsIntent::OpenModels),
            ),
            (
                press(KeyCode::Char('/')),
                menu(),
                Some(ThreadsIntent::StartSearch),
            ),
            (
                KeyEvent::new(KeyCode::Char('/'), KeyModifiers::SHIFT),
                menu(),
                Some(ThreadsIntent::StartSearch),
            ),
            (
                press(KeyCode::Char('f')),
                menu(),
                Some(ThreadsIntent::ToggleShowAll),
            ),
            (press(KeyCode::Up), menu(), Some(ThreadsIntent::SelectionUp)),
            (
                press(KeyCode::Char('k')),
                menu(),
                Some(ThreadsIntent::SelectionUp),
            ),
            (
                press(KeyCode::Down),
                menu(),
                Some(ThreadsIntent::SelectionDown),
            ),
            (
                press(KeyCode::Char('j')),
                menu(),
                Some(ThreadsIntent::SelectionDown),
            ),
            (press(KeyCode::Esc), menu(), Some(ThreadsIntent::Cancel)),
            // The app-wide keys and the keys of other screens are not the menu's.
            (press(KeyCode::Char('q')), menu(), None),
            (
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                menu(),
                None,
            ),
            (press(KeyCode::Char('x')), menu(), None),
        ] {
            assert_eq!(resolve(key, &context), expected, "{key:?} in {context:?}");
        }
    }

    #[test]
    fn the_search_field_takes_the_letters_the_menu_would_use() {
        for (key, expected) in [
            (
                press(KeyCode::Char('x')),
                Some(ThreadsIntent::PushSearchChar),
            ),
            (
                KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT),
                Some(ThreadsIntent::PushSearchChar),
            ),
            (
                press(KeyCode::Backspace),
                Some(ThreadsIntent::PopSearchChar),
            ),
            (press(KeyCode::Enter), Some(ThreadsIntent::Open)),
            (
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                Some(ThreadsIntent::Cancel),
            ),
            (
                KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
                Some(ThreadsIntent::Cancel),
            ),
            (press(KeyCode::Esc), Some(ThreadsIntent::Cancel)),
            (press(KeyCode::Up), Some(ThreadsIntent::SelectionUp)),
            (press(KeyCode::Down), Some(ThreadsIntent::SelectionDown)),
            (
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
                Some(ThreadsIntent::SelectionUp),
            ),
            (
                KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
                Some(ThreadsIntent::SelectionUp),
            ),
            (
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
                Some(ThreadsIntent::SelectionDown),
            ),
            (
                KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
                Some(ThreadsIntent::SelectionDown),
            ),
            // Letters that act on the menu type into the search instead.
            (
                press(KeyCode::Char('n')),
                Some(ThreadsIntent::PushSearchChar),
            ),
            (
                press(KeyCode::Char('a')),
                Some(ThreadsIntent::PushSearchChar),
            ),
            (
                press(KeyCode::Char('w')),
                Some(ThreadsIntent::PushSearchChar),
            ),
            (
                press(KeyCode::Char('q')),
                Some(ThreadsIntent::PushSearchChar),
            ),
            (
                press(KeyCode::Char('/')),
                Some(ThreadsIntent::PushSearchChar),
            ),
        ] {
            assert_eq!(resolve(key, &search()), expected, "{key:?}");
        }
    }

    #[test]
    fn a_busy_loop_and_a_missing_selection_decline_the_keys_that_need_them() {
        let busy = ThreadsContext {
            busy: true,
            ..menu()
        };
        assert_eq!(resolve(press(KeyCode::Enter), &busy), None);
        assert_eq!(resolve(press(KeyCode::Right), &busy), None);
        assert_eq!(resolve(press(KeyCode::Char('n')), &busy), None);
        // Scrolling and the keys that only change how the menu looks keep working.
        assert_eq!(
            resolve(press(KeyCode::Down), &busy),
            Some(ThreadsIntent::SelectionDown)
        );
        assert_eq!(
            resolve(press(KeyCode::Char('w')), &busy),
            Some(ThreadsIntent::ToggleWorktrees)
        );

        let empty = ThreadsContext {
            selected: false,
            ..menu()
        };
        assert_eq!(resolve(press(KeyCode::Enter), &empty), None);
        assert_eq!(resolve(press(KeyCode::Char('a')), &empty), None);
        let searching_empty = ThreadsContext {
            selected: false,
            ..search()
        };
        assert_eq!(resolve(press(KeyCode::Enter), &searching_empty), None);
    }

    #[test]
    fn only_the_bindings_that_opt_in_repeat_on_the_thread_menu() {
        let repeat = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        for code in [KeyCode::Enter, KeyCode::Right, KeyCode::Char('l')] {
            assert_eq!(
                resolve(repeat(code), &menu()),
                Some(ThreadsIntent::Open),
                "{code:?}"
            );
        }
        // Everything else waits for a press.
        assert_eq!(resolve(repeat(KeyCode::Down), &menu()), None);
        assert_eq!(resolve(repeat(KeyCode::Char('w')), &menu()), None);
        assert_eq!(resolve(repeat(KeyCode::Char('x')), &menu()), None);
        // The search field keeps typing and keeps moving through the matches.
        assert_eq!(
            resolve(repeat(KeyCode::Char('x')), &search()),
            Some(ThreadsIntent::PushSearchChar)
        );
        assert_eq!(
            resolve(repeat(KeyCode::Backspace), &search()),
            Some(ThreadsIntent::PopSearchChar)
        );
        assert_eq!(
            resolve(repeat(KeyCode::Up), &search()),
            Some(ThreadsIntent::SelectionUp)
        );
        assert_eq!(resolve(repeat(KeyCode::Enter), &search()), None);
        // A release never carries an intent, whatever the binding says.
        let release =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(resolve(release, &menu()), None);
    }
}
