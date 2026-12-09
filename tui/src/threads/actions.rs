use std::{collections::VecDeque, future::Future, time::Duration};

use crossterm::event::{Event, KeyCode, KeyEventKind, MouseEventKind};
use futures_util::{Stream, StreamExt};
use ratatui::backend::Backend;
use t2code_app::threads::HarnessThreadListResult;
use t2code_harness::{HarnessSet, HarnessThread};
use tokio::time::{Instant, MissedTickBehavior};

use super::super::{Screen, Tui};
use super::models::ModelPickerTarget;
use super::{ThreadAction, ThreadKey, displayed_threads, thread_title};

impl Tui {
    pub(crate) fn is_thread_action_event(&self, event: &Event) -> bool {
        if self.screen != Screen::Threads {
            return false;
        }
        if self.threads.models.is_open() {
            return false;
        }
        let Event::Key(key) = event else {
            return false;
        };
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.kind == KeyEventKind::Repeat {
            return self.threads.pending_delete.is_none()
                && (matches!(key.code, KeyCode::Enter | KeyCode::Right)
                    || (key.code == KeyCode::Char('l') && key.modifiers.is_empty()));
        }
        if self.threads.pending_delete.is_some() {
            return matches!(key.code, KeyCode::Esc | KeyCode::Char('y' | 'Y'));
        }
        matches!(key.code, KeyCode::Enter | KeyCode::Right)
            || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('l' | 'n' | 'd')))
    }

    pub(crate) fn thread_action_for_event(&self, event: &Event) -> Option<ThreadAction> {
        if self.threads.models.is_open() {
            return None;
        }
        let Event::Key(key) = event else {
            return None;
        };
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

    pub(crate) async fn execute_thread_action_without_redraw(
        &mut self,
        action: ThreadAction,
        harnesses: &(impl HarnessSet + ?Sized),
    ) {
        match action {
            ThreadAction::ToggleWorktrees => {
                if let Err(error) = self.app.toggle_worktrees() {
                    self.app
                        .set_thread_status(Some(t2code_app::threads::ThreadStatus::error(
                            format!("Could not toggle worktrees: {error:#}"),
                        )));
                }
            }
            ThreadAction::Create => {
                if self.threads.models.loading {
                    return;
                }
                if self.app.create_thread(harnesses).await.is_ok() {
                    self.open_conversation();
                }
            }
            ThreadAction::Open(thread) => {
                if self.app.open_thread(thread, harnesses).await.is_ok() {
                    self.open_conversation();
                }
            }
            ThreadAction::RequestDelete(thread) => {
                self.threads.pending_delete = Some(thread);
                self.app.set_thread_status(None);
            }
            ThreadAction::Delete(thread) => {
                self.threads.pending_delete = None;
                if self.app.delete_thread(&thread, harnesses).await.is_ok() {
                    self.threads.selected = self
                        .threads
                        .selected
                        .min(self.app.threads().items().len().saturating_sub(1));
                }
            }
            ThreadAction::CancelDelete => {
                self.threads.pending_delete = None;
                self.app.set_thread_status(None);
            }
        }
    }

    /// Returns `true` to continue the event loop, or `false` when the user confirms
    /// quitting during a pending operation. Backend failures are displayed in the UI.
    pub(crate) async fn execute_thread_action<B, H, S>(
        &mut self,
        action: ThreadAction,
        harnesses: &H,
        terminal: &mut ratatui::Terminal<B>,
        input_events: &mut S,
        pending_events: &mut VecDeque<Event>,
    ) -> anyhow::Result<bool>
    where
        B: Backend,
        H: HarnessSet + ?Sized,
        S: Stream<Item = std::io::Result<Event>> + Unpin,
    {
        match action {
            ThreadAction::Create => {
                if self.threads.models.loading {
                    return Ok(true);
                }
                let future = self.app.prepare_thread_creation(harnesses);
                let Some(result) = self
                    .wait_for_future_with_redraw(terminal, future, input_events, pending_events)
                    .await?
                else {
                    return Ok(false);
                };
                if self.app.apply_thread_creation_result(result).is_ok() {
                    self.open_conversation();
                }
            }
            ThreadAction::Open(thread) => {
                let name = thread_title(&thread);
                if self
                    .app
                    .prepare_thread_open(&thread, format!("Opening {name}"))
                {
                    self.open_conversation();
                    return Ok(true);
                }
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir().to_path_buf());
                let harness = harnesses.resolve_harness(Some(&thread.harness_id));
                let result = self
                    .wait_for_future_with_redraw(
                        terminal,
                        async { harness?.load_thread(&working_dir, &thread.id).await },
                        input_events,
                        pending_events,
                    )
                    .await?;
                let Some(result) = result else {
                    return Ok(false);
                };
                if self.app.apply_thread_open_result(thread, result).is_ok() {
                    self.open_conversation();
                }
            }
            ThreadAction::RequestDelete(thread) => {
                self.execute_thread_action_without_redraw(
                    ThreadAction::RequestDelete(thread),
                    harnesses,
                )
                .await;
            }
            ThreadAction::Delete(thread) => {
                self.threads.pending_delete = None;
                self.app.prepare_thread_deletion(&thread).await;
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir().to_path_buf());
                let thread_id = thread.id.clone();
                let harness = harnesses.resolve_harness(Some(&thread.harness_id));
                let result = self
                    .wait_for_future_with_redraw(
                        terminal,
                        async { harness?.delete_thread(&working_dir, &thread_id).await },
                        input_events,
                        pending_events,
                    )
                    .await?;
                let Some(result) = result else {
                    return Ok(false);
                };
                let result = self.app.apply_thread_deletion_result(&thread, result);
                if result.is_ok() {
                    self.threads.selected = self
                        .threads
                        .selected
                        .min(self.app.threads().items().len().saturating_sub(1));
                }
            }
            ThreadAction::CancelDelete => {
                self.execute_thread_action_without_redraw(ThreadAction::CancelDelete, harnesses)
                    .await;
            }
            ThreadAction::ToggleWorktrees => {
                self.execute_thread_action_without_redraw(ThreadAction::ToggleWorktrees, harnesses)
                    .await;
            }
        }
        Ok(true)
    }

    pub(crate) async fn wait_for_future_with_redraw<B, F, O, S>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
        future: F,
        input_events: &mut S,
        pending_events: &mut VecDeque<Event>,
    ) -> anyhow::Result<Option<O>>
    where
        B: Backend,
        F: Future<Output = O>,
        S: Stream<Item = std::io::Result<Event>> + Unpin,
    {
        let mut future = Box::pin(future);
        let mut redraw_ticks = tokio::time::interval_at(
            Instant::now() + Duration::from_millis(150),
            Duration::from_millis(100),
        );
        redraw_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = &mut future => return Ok(Some(result)),
                event = input_events.next() => {
                    let event = event
                        .ok_or_else(|| anyhow::anyhow!("terminal input stream closed"))??;
                    self.reset_quit_on_input(&event);
                    if super::super::is_quit_key(&event) {
                        if self.confirm_quit().is_break() {
                            return Ok(None);
                        }
                    } else {
                        pending_events.push_back(event);
                    }
                },
                _ = async {
                    tokio::time::sleep_until(self.quit_deadline.expect("quit confirmation is pending")).await;
                }, if self.quit_deadline.is_some() => {
                    self.quit_deadline = None;
                },
                _ = redraw_ticks.tick() => {
                    self.spinner_frame = self.spinner_frame.wrapping_add(1);
                }
            }
            terminal
                .draw(|frame| super::super::draw(frame, self))
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
    }

    pub(crate) fn selected_thread(&self) -> Option<&HarnessThread> {
        displayed_threads(&self.app, self.threads.order.as_deref()).nth(self.threads.selected)
    }

    #[cfg(test)]
    pub(crate) async fn refresh_threads(&mut self, harnesses: &(impl HarnessSet + ?Sized)) {
        let selected = self.selected_thread().cloned();
        if self.app.refresh_threads(harnesses).await {
            self.update_thread_order();
            self.restore_thread_selection(selected.as_ref());
        }
    }

    pub(crate) fn apply_harness_thread_refresh_results(
        &mut self,
        results: Vec<HarnessThreadListResult>,
    ) {
        let selected = self.selected_thread().cloned();
        if self.app.apply_harness_thread_refresh_results(results) {
            self.update_thread_order();
            self.restore_thread_selection(selected.as_ref());
        }
    }

    #[cfg(test)]
    pub(crate) fn apply_thread_refresh_result(
        &mut self,
        result: anyhow::Result<Vec<HarnessThread>>,
    ) {
        let selected = self.selected_thread().cloned();
        if self.app.apply_thread_refresh_result(result) {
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
                displayed_threads(&self.app, self.threads.order.as_deref()).position(|thread| {
                    thread.harness_id == selected.harness_id
                        && thread.id == selected.id
                        && thread.working_dir == selected.working_dir
                })
            })
            .unwrap_or_else(|| {
                self.threads
                    .selected
                    .min(self.app.threads().items().len().saturating_sub(1))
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
            && let Some(index) = displayed_threads(&self.app, self.threads.order.as_deref())
                .position(|thread| {
                    thread.harness_id == current.harness_id
                        && thread.id == current.id
                        && thread.working_dir == current.working_dir
                })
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
                            .move_selection_down(self.app.threads().items().len()),
                        _ => break,
                    }
                }
                return;
            }
            _ => return,
        };
        if self.threads.pending_delete.is_some() {
            if let Some(action) = self.thread_action_for_event(&Event::Key(key)) {
                self.execute_thread_action_without_redraw(action, harnesses)
                    .await;
            }
            return;
        }
        match key.code {
            KeyCode::Char('m') if key.modifiers.is_empty() => {
                self.threads.models.open(
                    self.app.new_thread_harness_id(),
                    self.app.new_thread_settings(),
                    ModelPickerTarget::NewThread,
                );
            }
            KeyCode::Up => self.threads.move_selection_up(),
            KeyCode::Down => self
                .threads
                .move_selection_down(self.app.threads().items().len()),
            KeyCode::Char('k') if key.modifiers.is_empty() => self.threads.move_selection_up(),
            KeyCode::Char('j') if key.modifiers.is_empty() => self
                .threads
                .move_selection_down(self.app.threads().items().len()),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l' | 'n' | 'd' | 'w') => {
                if let Some(action) = self.thread_action_for_event(&Event::Key(key)) {
                    self.execute_thread_action_without_redraw(action, harnesses)
                        .await;
                }
            }
            _ => {}
        }
    }
}
