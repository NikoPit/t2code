use std::{future::Future, pin::Pin};

use crossterm::event::{Event, KeyCode, KeyEventKind, MouseEventKind};
use t2code_app::threads::HarnessThreadListResult;
use t2code_harness::{HarnessSet, HarnessThread, ThreadMessage};

use super::super::{Screen, Tui};
use super::models::ModelPickerTarget;
use super::{ThreadAction, ThreadKey, displayed_threads, thread_title};

pub(crate) enum ThreadActionOutcome {
    Created(anyhow::Result<HarnessThread>),
    Opened {
        thread: HarnessThread,
        result: anyhow::Result<Vec<ThreadMessage>>,
    },
    Deleted {
        thread: HarnessThread,
        result: anyhow::Result<()>,
    },
}

pub(crate) type PendingThreadAction<'a> = Pin<Box<dyn Future<Output = ThreadActionOutcome> + 'a>>;

impl Tui {
    pub(crate) fn thread_action_for_event(&self, event: &Event) -> Option<ThreadAction> {
        if self.screen != Screen::Threads || self.threads.models.is_open() {
            return None;
        }
        let Event::Key(key) = event else {
            return None;
        };
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.kind == KeyEventKind::Repeat {
            if self.threads.pending_delete.is_some() {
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
        if let Some(thread) = &self.threads.pending_delete {
            return match (key.code, key.modifiers.is_empty()) {
                (KeyCode::Char('y' | 'Y'), true) => Some(ThreadAction::Delete(thread.clone())),
                (KeyCode::Esc, _) => Some(ThreadAction::CancelDelete),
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
            KeyCode::Char('d') if key.modifiers.is_empty() => self
                .selected_thread()
                .cloned()
                .map(ThreadAction::RequestDelete),
            _ => None,
        }
    }

    /// Runs immediate thread actions inline and returns a background future for slow harness calls.
    pub(crate) async fn start_thread_action<'a, H: HarnessSet + ?Sized>(
        &mut self,
        action: ThreadAction,
        harnesses: &'a H,
    ) -> Option<PendingThreadAction<'a>> {
        self.app.clear_thread_error();
        match action {
            ThreadAction::ToggleWorktrees => {
                if let Err(error) = self.app.toggle_worktrees() {
                    self.app
                        .set_thread_status(Some(t2code_app::threads::ThreadStatus::error(
                            format!("Could not toggle worktrees: {error:#}"),
                        )));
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
                let name = thread_title(&thread);
                if self
                    .app
                    .prepare_thread_open(&thread, format!("Opening {name}"))
                {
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
            ThreadAction::RequestDelete(thread) => {
                self.threads.pending_delete = Some(thread);
                self.app.set_thread_status(None);
                None
            }
            ThreadAction::Delete(thread) => {
                self.threads.pending_delete = None;
                self.app.prepare_thread_deletion(&thread).await;
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir().to_path_buf());
                let harness = harnesses.resolve_harness(Some(&thread.harness_id));
                Some(Box::pin(async move {
                    let result = match harness {
                        Ok(harness) => harness.delete_thread(&working_dir, &thread.id).await,
                        Err(error) => Err(error),
                    };
                    ThreadActionOutcome::Deleted { thread, result }
                }))
            }
            ThreadAction::CancelDelete => {
                self.threads.pending_delete = None;
                self.app.set_thread_status(None);
                None
            }
        }
    }

    pub(crate) fn finish_thread_action(&mut self, outcome: ThreadActionOutcome) {
        match outcome {
            ThreadActionOutcome::Created(result) => {
                if self.app.apply_thread_creation_result(result).is_ok() {
                    self.open_conversation();
                }
            }
            ThreadActionOutcome::Opened { thread, result } => {
                if self.app.apply_thread_open_result(thread, result).is_ok() {
                    self.open_conversation();
                }
            }
            ThreadActionOutcome::Deleted { thread, result } => {
                if self
                    .app
                    .apply_thread_deletion_result(&thread, result)
                    .is_ok()
                {
                    self.threads.selected = self
                        .threads
                        .selected
                        .min(self.displayed_thread_count().saturating_sub(1));
                }
            }
        }
    }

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
        if self.app.refresh_threads(harnesses).await {
            self.update_thread_order();
            self.restore_thread_selection(selected.as_ref());
        }
    }

    pub(crate) fn apply_thread_refresh_results(&mut self, results: Vec<HarnessThreadListResult>) {
        let selected = self.selected_thread().cloned();
        if self.app.apply_thread_refresh_results(results) {
            self.update_thread_order();
            self.restore_thread_selection(selected.as_ref());
        }
    }

    fn update_thread_order(&mut self) {
        let current = self
            .app
            .threads()
            .items()
            .iter()
            .map(ThreadKey::from)
            .collect::<Vec<_>>();
        let Some(order) = &mut self.threads.order else {
            self.threads.order = Some(current);
            return;
        };
        for key in current {
            if !order.contains(&key) {
                order.push(key);
            }
        }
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

    pub(crate) fn show_threads(&mut self) {
        self.screen = Screen::Threads;
        self.threads.order = None;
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
        self.threads.refresh_requested = true;
    }

    pub(crate) async fn handle_threads_event(
        &mut self,
        event: Event,
        harnesses: &(impl HarnessSet + ?Sized),
    ) {
        if self.threads.models.is_open() {
            self.threads.models.handle_event(event, &mut self.app);
            return;
        }
        if let Some(action) = self.thread_action_for_event(&event) {
            self.run_thread_action(action, harnesses).await;
            return;
        }
        let key = match event {
            Event::Key(key) => key,
            Event::Mouse(mouse) => {
                if self.threads.pending_delete.is_some() {
                    return;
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
                return;
            }
            _ => return,
        };
        if self.threads.pending_delete.is_some() {
            return;
        }
        match key.code {
            KeyCode::Esc if key.modifiers.is_empty() => {
                self.app.clear_thread_error();
            }
            KeyCode::Char('m') if key.modifiers.is_empty() => {
                self.app.clear_thread_error();
                self.threads.models.open(
                    self.app.new_thread_harness_id(),
                    self.app.new_thread_settings(),
                    ModelPickerTarget::NewThread,
                );
            }
            KeyCode::Char('a') if key.modifiers.is_empty() => {
                self.app.clear_thread_error();
                self.toggle_show_all_threads();
            }
            KeyCode::Up => {
                self.app.clear_thread_error();
                self.threads.move_selection_up();
            }
            KeyCode::Down => {
                self.app.clear_thread_error();
                self.threads
                    .move_selection_down(self.displayed_thread_count());
            }
            KeyCode::Char('k') if key.modifiers.is_empty() => {
                self.app.clear_thread_error();
                self.threads.move_selection_up();
            }
            KeyCode::Char('j') if key.modifiers.is_empty() => {
                self.app.clear_thread_error();
                self.threads
                    .move_selection_down(self.displayed_thread_count());
            }
            _ => {}
        }
    }
}
