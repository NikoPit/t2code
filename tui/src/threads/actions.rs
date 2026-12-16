use std::{future::Future, pin::Pin};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use t2code_app::threads::HarnessThreadListResult;
use t2code_harness::{HarnessSet, HarnessThread, LoadedThread};

use super::super::{
    Screen, Tui,
    effects::{Effect, InputContext},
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

impl ThreadAction {
    /// Whether performing the action waits on a harness, which makes the loop busy.
    fn waits_on_harness(&self) -> bool {
        matches!(self, Self::Create | Self::Open(_) | Self::Archive(_))
    }
}

impl Tui {
    /// Returns the action `event` asks for, or `None` when it asks for nothing or would start a
    /// second action while one is already running.
    pub(crate) fn thread_action_for_event(
        &self,
        event: &Event,
        context: &InputContext,
    ) -> Option<ThreadAction> {
        let action = self.matching_thread_action(event)?;
        (!context.busy || !action.waits_on_harness()).then_some(action)
    }

    fn matching_thread_action(&self, event: &Event) -> Option<ThreadAction> {
        if self.screen != Screen::Threads || self.threads.models.is_open() {
            return None;
        }
        let Event::Key(key) = event else {
            return None;
        };
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if self.threads.is_searching() {
            return match (key.code, key.modifiers, key.kind) {
                (KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Press) => {
                    self.selected_thread().cloned().map(ThreadAction::Open)
                }
                _ => None,
            };
        }
        if key.kind == KeyEventKind::Repeat {
            if self.threads.pending_archive.is_some() {
                return None;
            }
            return match key.code {
                KeyCode::Enter | KeyCode::Right => {
                    self.selected_thread().cloned().map(ThreadAction::Open)
                }
                KeyCode::Char('l') if key.modifiers.is_empty() => {
                    self.selected_thread().cloned().map(ThreadAction::Open)
                }
                _ => None,
            };
        }
        if let Some(thread) = &self.threads.pending_archive {
            return match (key.code, key.modifiers.is_empty()) {
                (KeyCode::Char('y' | 'Y'), true) => Some(ThreadAction::Archive(thread.clone())),
                (KeyCode::Esc, _) => Some(ThreadAction::CancelArchive),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Enter | KeyCode::Right => {
                self.selected_thread().cloned().map(ThreadAction::Open)
            }
            KeyCode::Char('l') if key.modifiers.is_empty() => {
                self.selected_thread().cloned().map(ThreadAction::Open)
            }
            KeyCode::Char('n') if key.modifiers.is_empty() => Some(ThreadAction::Create),
            KeyCode::Char('w') if key.modifiers.is_empty() => Some(ThreadAction::ToggleWorktrees),
            KeyCode::Char('a') if key.modifiers.is_empty() => self
                .selected_thread()
                .cloned()
                .map(ThreadAction::RequestArchive),
            _ => None,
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

    fn handle_thread_search_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE)
            | (KeyCode::Char('c' | 'C'), KeyModifiers::CONTROL)
                if key.kind == KeyEventKind::Press =>
            {
                let search = self.threads.search.take().expect("thread search is active");
                self.threads.selected = 0;
                self.restore_thread_selection(search.previous_selection.as_ref());
            }
            (KeyCode::Up, KeyModifiers::NONE)
            | (KeyCode::Char('p' | 'k'), KeyModifiers::CONTROL) => self.threads.move_selection_up(),
            (KeyCode::Down, KeyModifiers::NONE)
            | (KeyCode::Char('n' | 'j'), KeyModifiers::CONTROL) => self
                .threads
                .move_selection_down(self.displayed_thread_count()),
            (KeyCode::Backspace, KeyModifiers::NONE) => self.edit_thread_search(|query| {
                query.pop();
            }),
            (KeyCode::Char(ch), modifiers)
                if (modifiers - KeyModifiers::SHIFT).is_empty() && !ch.is_control() =>
            {
                self.edit_thread_search(|query| query.push(ch));
            }
            _ => {}
        }
    }

    /// Applies `event` to the thread menu and returns the effects the loop has to perform.
    pub(crate) fn handle_threads_event(
        &mut self,
        event: Event,
        context: &InputContext,
    ) -> Vec<Effect> {
        if self.threads.models.is_open() {
            return self.threads.models.handle_event(event, &mut self.app);
        }
        if let Some(action) = self.thread_action_for_event(&event, context) {
            return vec![Effect::ThreadAction(action)];
        }
        let key = match event {
            Event::Key(key) => key,
            Event::Paste(text) if self.threads.is_searching() => {
                self.edit_thread_search(|query| {
                    query.extend(text.chars().filter(|ch| !ch.is_control()))
                });
                return Vec::new();
            }
            Event::Mouse(mouse) => {
                if self.threads.pending_archive.is_some() {
                    return Vec::new();
                }
                for _ in 0..3 {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => self.threads.move_selection_up(),
                        MouseEventKind::ScrollDown => self
                            .threads
                            .move_selection_down(self.displayed_thread_count()),
                        _ => break,
                    }
                }
                return Vec::new();
            }
            _ => return Vec::new(),
        };
        if self.threads.pending_archive.is_some() {
            return Vec::new();
        }
        if self.threads.is_searching() {
            self.handle_thread_search_key(key);
            return Vec::new();
        }
        let mut effects = Vec::new();
        match key.code {
            KeyCode::Esc if key.modifiers.is_empty() => {
                self.toasts.clear();
            }
            KeyCode::Char('m') if key.modifiers.is_empty() => {
                effects.extend(self.threads.models.open(
                    self.app.new_thread_harness_id(),
                    self.app.new_thread_settings(),
                    ModelPickerTarget::NewThread,
                ));
            }
            KeyCode::Char('/') if (key.modifiers - KeyModifiers::SHIFT).is_empty() => {
                self.threads.search = Some(ThreadSearch {
                    query: String::new(),
                    previous_selection: self.selected_thread().cloned(),
                });
            }
            KeyCode::Char('f') if key.modifiers.is_empty() => self.toggle_show_all_threads(),
            KeyCode::Up => self.threads.move_selection_up(),
            KeyCode::Down => self
                .threads
                .move_selection_down(self.displayed_thread_count()),
            KeyCode::Char('k') if key.modifiers.is_empty() => self.threads.move_selection_up(),
            KeyCode::Char('j') if key.modifiers.is_empty() => self
                .threads
                .move_selection_down(self.displayed_thread_count()),
            _ => {}
        }
        effects
    }
}
