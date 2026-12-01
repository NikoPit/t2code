use std::{future::Future, time::Duration};

use crossterm::event::{Event, KeyCode, KeyEventKind, MouseEventKind};
use ratatui::{
    backend::Backend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use t2code_app::{
    conversation::Conversation,
    threads::{ThreadStatus, Threads},
};
use t2code_harness::{Harness, HarnessThread};

use super::wrapping::{display_path, truncate_with_ellipsis, wrap_with_indent};
use super::{Screen, Tui};

pub(super) enum ThreadAction {
    Create,
    Open(HarnessThread),
    RequestDelete(HarnessThread),
    Delete(HarnessThread),
    CancelDelete,
}

#[derive(Default)]
pub(super) struct ThreadListView {
    pub(super) selected: usize,
    pub(super) refresh_requested: bool,
    pub(super) pending_delete: Option<HarnessThread>,
}

impl ThreadListView {
    pub(super) fn move_selection_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub(super) fn move_selection_down(&mut self, thread_count: usize) {
        if thread_count > 0 {
            self.selected = (self.selected + 1).min(thread_count - 1);
        }
    }

    pub(super) fn draw(
        &self,
        frame: &mut ratatui::Frame<'_>,
        threads: &Threads,
        conversations: &Conversation,
        spinner_frame: usize,
        quit_pending: bool,
    ) {
        let areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(u16::from(quit_pending || threads.status.is_some())),
            ])
            .split(frame.area());

        frame.render_widget(
            Paragraph::new("Threads").style(Style::default().add_modifier(Modifier::BOLD)),
            areas[0],
        );

        let mut groups = Vec::<(Option<std::path::PathBuf>, Vec<usize>)>::new();
        for (index, thread) in threads.items.iter().enumerate() {
            let directory = thread.working_dir.clone();
            if let Some((_, indices)) = groups.iter_mut().find(|(path, _)| *path == directory) {
                indices.push(index);
            } else {
                groups.push((directory, vec![index]));
            }
        }

        let mut lines = Vec::new();
        let mut selected_row = 0;
        let group_count = groups.len();
        for (group_index, (directory, thread_indices)) in groups.into_iter().enumerate() {
            let heading = directory
                .as_deref()
                .map(display_path)
                .unwrap_or_else(|| "Unknown working directory".to_owned());
            let heading_style = Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD);
            for line in wrap_with_indent(&heading, areas[1].width, "", "") {
                lines.push(Line::from(Span::styled(line, heading_style)));
            }

            for index in thread_indices {
                let thread = &threads.items[index];
                let selected = index == self.selected;
                if selected {
                    selected_row = lines.len();
                }
                let marker_style = if selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let title_style = if selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let marker = if selected { "› " } else { "  " };
                let initial_indent = format!("  {marker}");
                let prefix_width = UnicodeWidthStr::width(initial_indent.as_str()) as u16;
                let status = if conversations.thread_is_running(thread) {
                    Some(("(Running)", Color::Green))
                } else if conversations.thread_has_unread_completion(thread) {
                    Some(("(Unread)", Color::Blue))
                } else {
                    None
                };
                let status = status.filter(|(label, _)| {
                    areas[1].width >= prefix_width + UnicodeWidthStr::width(*label) as u16 + 2
                });
                let label_width = status
                    .map(|(label, _)| UnicodeWidthStr::width(label) as u16)
                    .unwrap_or(0);
                let title_width = areas[1].width.saturating_sub(
                    prefix_width + if status.is_some() { label_width + 2 } else { 0 },
                );
                let title = truncate_with_ellipsis(thread_title(thread), title_width);
                let title_width = UnicodeWidthStr::width(title.as_str()) as u16;
                let mut row = vec![
                    Span::raw("  "),
                    Span::styled(marker, marker_style),
                    Span::styled(title, title_style),
                ];
                if let Some((label, color)) = status {
                    let spacer_width = areas[1]
                        .width
                        .saturating_sub(prefix_width + title_width + label_width);
                    row.push(Span::raw(" ".repeat(spacer_width as usize)));
                    let label_style = Style::default().fg(color);
                    row.push(Span::styled(label, label_style));
                }
                lines.push(Line::from(row));
            }
            if group_index + 1 < group_count {
                lines.push(Line::default());
            }
        }

        if threads.items.is_empty() {
            lines.push(Line::from(Span::styled(
                "No threads",
                Style::default().fg(Color::DarkGray),
            )));
        }

        let offset = selected_row
            .saturating_add(1)
            .saturating_sub(areas[1].height as usize);
        frame.render_widget(
            Paragraph::new(Text::from(lines)).scroll((offset.min(u16::MAX as usize) as u16, 0)),
            areas[1],
        );
        if !quit_pending && let Some(status) = &threads.status {
            super::status::draw_thread(frame, areas[2], status, spinner_frame);
        }
        if let Some(thread) = &self.pending_delete {
            let area = frame.area();
            draw_delete_confirmation(frame, area, thread);
        }
        if quit_pending {
            super::status::draw_quit_confirmation(frame, areas[2]);
        }
    }
}

fn draw_delete_confirmation(frame: &mut ratatui::Frame<'_>, area: Rect, thread: &HarnessThread) {
    let width = area.width.min(64);
    let height = area.height.min(4);
    let dialog = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, dialog);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Red));
    let inner = block.inner(dialog);
    frame.render_widget(block, dialog);

    let title_width = inner.width.saturating_sub(10);
    let title = truncate_with_ellipsis(thread_title(thread), title_width);
    let prompt = Line::from(vec![
        Span::raw("Delete "),
        Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("?"),
    ]);
    let actions = Line::from(vec![
        Span::styled(
            "y",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Delete    ", Style::default().fg(Color::Red)),
        Span::styled(
            "Esc",
            Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Cancel", Style::default().fg(Color::Gray)),
    ]);
    frame.render_widget(
        Paragraph::new(vec![prompt, actions])
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        inner,
    );
}

impl Tui {
    pub(super) fn is_thread_action_event(&self, event: &Event) -> bool {
        if self.screen != Screen::Threads {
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

    pub(super) fn thread_action_for_event(&self, event: &Event) -> Option<ThreadAction> {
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
            KeyCode::Char('d') if key.modifiers.is_empty() => self
                .selected_thread()
                .cloned()
                .map(ThreadAction::RequestDelete),
            _ => None,
        }
    }

    async fn execute_thread_action_without_redraw(
        &mut self,
        action: ThreadAction,
        harness: &impl Harness,
    ) {
        match action {
            ThreadAction::Create => {
                if self.app.create_thread(harness).await.is_ok() {
                    self.open_conversation();
                }
            }
            ThreadAction::Open(thread) => {
                if self.app.conversation.focus_thread(&thread) {
                    self.app.threads.status = None;
                    self.open_conversation();
                    return;
                }
                if self.app.open_thread(thread, harness).await.is_ok() {
                    self.open_conversation();
                }
            }
            ThreadAction::RequestDelete(thread) => {
                self.threads.pending_delete = Some(thread);
                self.app.threads.status = None;
            }
            ThreadAction::Delete(thread) => {
                self.threads.pending_delete = None;
                if self.app.delete_thread(&thread, harness).await.is_ok() {
                    self.threads.selected = self
                        .threads
                        .selected
                        .min(self.app.threads.items.len().saturating_sub(1));
                }
            }
            ThreadAction::CancelDelete => {
                self.threads.pending_delete = None;
                self.app.threads.status = None;
            }
        }
    }

    pub(super) async fn execute_thread_action<B, H>(
        &mut self,
        action: ThreadAction,
        harness: &H,
        terminal: &mut ratatui::Terminal<B>,
    ) -> anyhow::Result<()>
    where
        B: Backend,
        H: Harness,
    {
        match action {
            ThreadAction::Create => {
                self.app.threads.status = Some(ThreadStatus::info("Creating thread"));
                let working_dir = self.app.working_dir.clone();
                let result = self
                    .wait_for_future_with_redraw(terminal, async {
                        harness.create_thread(&working_dir).await
                    })
                    .await?;
                match result {
                    Ok(thread) => {
                        self.app.open_created_thread(thread);
                        self.open_conversation();
                    }
                    Err(error) => {
                        self.app.threads.status = Some(ThreadStatus::error(error.to_string()));
                    }
                }
            }
            ThreadAction::Open(thread) => {
                if self.app.conversation.focus_thread(&thread) {
                    self.app.threads.status = None;
                    self.open_conversation();
                    return Ok(());
                }
                let name = thread_title(&thread);
                self.app.threads.status = Some(ThreadStatus::info(format!("Opening {name}")));
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir.clone());
                let result = self
                    .wait_for_future_with_redraw(terminal, async {
                        harness.load_thread(&working_dir, &thread.id).await
                    })
                    .await?;
                match result {
                    Ok(messages) => {
                        self.app.conversation.open(thread, messages);
                        self.app.threads.status = None;
                        self.open_conversation();
                    }
                    Err(error) => {
                        self.app.threads.status = Some(ThreadStatus::error(error.to_string()));
                    }
                }
            }
            ThreadAction::RequestDelete(thread) => {
                self.execute_thread_action_without_redraw(
                    ThreadAction::RequestDelete(thread),
                    harness,
                )
                .await;
            }
            ThreadAction::Delete(thread) => {
                self.threads.pending_delete = None;
                self.app.threads.status = Some(ThreadStatus::info("Deleting thread"));
                self.app.shutdown_thread_session(&thread).await;
                let working_dir = thread
                    .working_dir
                    .clone()
                    .unwrap_or_else(|| self.app.working_dir.clone());
                let thread_id = thread.id.clone();
                let result = self
                    .wait_for_future_with_redraw(terminal, async {
                        harness.delete_thread(&working_dir, &thread_id).await
                    })
                    .await?;
                let result = self.app.complete_thread_deletion(&thread, result);
                if result.is_ok() {
                    self.threads.selected = self
                        .threads
                        .selected
                        .min(self.app.threads.items.len().saturating_sub(1));
                }
            }
            ThreadAction::CancelDelete => {
                self.execute_thread_action_without_redraw(ThreadAction::CancelDelete, harness)
                    .await;
            }
        }
        Ok(())
    }

    async fn wait_for_future_with_redraw<B, F, O>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
        future: F,
    ) -> anyhow::Result<O>
    where
        B: Backend,
        F: Future<Output = O>,
    {
        let mut future = Box::pin(future);
        tokio::select! {
            result = &mut future => Ok(result),
            _ = tokio::time::sleep(Duration::from_millis(150)) => {
                loop {
                    terminal
                        .draw(|frame| super::draw(frame, self))
                        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                    tokio::select! {
                        result = &mut future => return Ok(result),
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {
                            self.spinner_frame = self.spinner_frame.wrapping_add(1);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn selected_thread(&self) -> Option<&HarnessThread> {
        self.app.threads.items.get(self.threads.selected)
    }

    #[cfg(test)]
    pub(super) async fn refresh_threads(&mut self, harness: &impl Harness) {
        self.complete_thread_refresh(harness.list_threads(&self.app.working_dir).await);
    }

    pub(super) fn complete_thread_refresh(&mut self, result: anyhow::Result<Vec<HarnessThread>>) {
        let selected = self.selected_thread().cloned();
        if self.app.complete_thread_refresh(result) {
            self.restore_thread_selection(selected.as_ref());
        }
    }

    pub(super) fn restore_thread_selection(&mut self, selected: Option<&HarnessThread>) {
        self.threads.selected = selected
            .and_then(|selected| {
                self.app.threads.items.iter().position(|thread| {
                    thread.id == selected.id && thread.working_dir == selected.working_dir
                })
            })
            .unwrap_or_else(|| {
                self.threads
                    .selected
                    .min(self.app.threads.items.len().saturating_sub(1))
            });
    }

    pub(super) fn show_threads(&mut self) {
        self.screen = Screen::Threads;
        if let Some(current) = self
            .app
            .conversation
            .focused_session()
            .and_then(|session| session.current_thread.as_ref())
            && let Some(index) = self.app.threads.items.iter().position(|thread| {
                thread.id == current.id && thread.working_dir == current.working_dir
            })
        {
            self.threads.selected = index;
        }
        self.app.threads.status = Some(ThreadStatus::info("Loading threads"));
        self.threads.refresh_requested = true;
    }

    pub(super) async fn handle_threads_event(&mut self, event: Event, harness: &impl Harness) {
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
                            .move_selection_down(self.app.threads.items.len()),
                        _ => break,
                    }
                }
                return;
            }
            _ => return,
        };
        if self.threads.pending_delete.is_some() {
            if let Some(action) = self.thread_action_for_event(&Event::Key(key)) {
                self.execute_thread_action_without_redraw(action, harness)
                    .await;
            }
            return;
        }
        match key.code {
            KeyCode::Up => self.threads.move_selection_up(),
            KeyCode::Down => self
                .threads
                .move_selection_down(self.app.threads.items.len()),
            KeyCode::Char('k') if key.modifiers.is_empty() => self.threads.move_selection_up(),
            KeyCode::Char('j') if key.modifiers.is_empty() => self
                .threads
                .move_selection_down(self.app.threads.items.len()),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l' | 'n' | 'd') => {
                if let Some(action) = self.thread_action_for_event(&Event::Key(key)) {
                    self.execute_thread_action_without_redraw(action, harness)
                        .await;
                }
            }
            _ => {}
        }
    }
}

fn thread_title(thread: &HarnessThread) -> &str {
    thread
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| (!thread.preview.trim().is_empty()).then_some(thread.preview.as_str()))
        .unwrap_or("New thread")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{dispatch, key, mouse_scroll};
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_app::threads::ThreadStatus;
    use t2code_harness::{
        RunHandle,
        test_support::{TestHarness, test_thread},
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn opening_keys_work_after_returning_left_during_a_refresh() {
        let harness = TestHarness::default();
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        for code in [KeyCode::Enter, KeyCode::Right, KeyCode::Char('l')] {
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
                let mut ui = crate::test_support::conversation_ui();
                dispatch(&mut ui, key(KeyCode::Left), &harness).await;
                assert_eq!(ui.screen, Screen::Threads);
                assert!(ui.threads.refresh_requested);

                let event = Event::Key(crossterm::event::KeyEvent::new_with_kind(
                    code,
                    KeyModifiers::empty(),
                    kind,
                ));
                assert!(ui.is_thread_action_event(&event), "{code:?} {kind:?}");
                ui.execute_thread_action(
                    ui.thread_action_for_event(&event).unwrap(),
                    &harness,
                    &mut terminal,
                )
                .await
                .unwrap();
                assert_eq!(ui.screen, Screen::Conversation);

                // A refresh completing after opening must preserve the screen.
                ui.complete_thread_refresh(Ok(vec![test_thread()]));
                assert_eq!(ui.screen, Screen::Conversation);
            }
        }
        assert!(harness.loaded_threads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn mouse_wheel_moves_thread_selection() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items = (0..6)
            .map(|index| HarnessThread {
                id: format!("thread-{index}"),
                name: None,
                preview: String::new(),
                working_dir: Some(std::env::temp_dir()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            })
            .collect();

        dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
        assert_eq!(ui.threads.selected, 3);

        dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollUp), &harness).await;
        assert_eq!(ui.threads.selected, 0);
    }

    #[tokio::test]
    async fn deleting_a_thread_requires_confirmation_and_can_be_cancelled() {
        let thread = test_thread();
        let thread_id = thread.id.clone();
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(thread.clone());
        ui.app.threads.items.push(HarnessThread {
            id: "thread-2".to_owned(),
            ..test_thread()
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();

        let request = key(KeyCode::Char('d'));
        assert!(ui.is_thread_action_event(&request));
        ui.execute_thread_action(
            ui.thread_action_for_event(&request).unwrap(),
            &harness,
            &mut terminal,
        )
        .await
        .unwrap();
        assert!(ui.threads.pending_delete.is_some());
        assert!(ui.app.threads.status.is_none());
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let row_text = |row| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
        };
        assert!(row_text(4).contains("Delete Test thread?"));
        assert!(!row_text(4).contains('"'));
        assert!(row_text(5).contains("y Delete    Esc Cancel"));
        assert!(!row_text(5).contains(['[', ']']));
        let buffer = terminal.backend().buffer();
        let confirm_key = buffer[(29, 5)].style();
        let delete_text = buffer[(31, 5)].style();
        let cancel_key = buffer[(41, 5)].style();
        let cancel_text = buffer[(45, 5)].style();
        assert_eq!(confirm_key.fg, Some(Color::Red));
        assert_eq!(delete_text.fg, confirm_key.fg);
        assert!(confirm_key.add_modifier.contains(Modifier::BOLD));
        assert!(!confirm_key.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!delete_text.add_modifier.contains(Modifier::BOLD));
        assert!(!delete_text.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(cancel_key.fg, Some(Color::Gray));
        assert_eq!(cancel_text.fg, cancel_key.fg);
        assert!(cancel_key.add_modifier.contains(Modifier::BOLD));
        assert!(!cancel_key.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!cancel_text.add_modifier.contains(Modifier::BOLD));
        assert!(!cancel_text.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!row_text(9).contains("Delete"));
        assert!(harness.deleted_threads.lock().unwrap().is_empty());
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        dispatch(
            &mut ui,
            crate::test_support::mouse_scroll(MouseEventKind::ScrollDown),
            &harness,
        )
        .await;
        assert!(ui.threads.pending_delete.as_ref() == Some(&thread));
        assert_eq!(ui.threads.selected, 0);
        assert!(ui.app.threads.status.is_none());
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ));
        assert!(!ui.is_thread_action_event(&quit));
        dispatch(&mut ui, quit.clone(), &harness).await;
        assert!(ui.handle_terminal_event(quit, &harness).await.is_break());

        let cancel = key(KeyCode::Esc);
        assert!(ui.is_thread_action_event(&cancel));
        ui.execute_thread_action(
            ui.thread_action_for_event(&cancel).unwrap(),
            &harness,
            &mut terminal,
        )
        .await
        .unwrap();
        assert_eq!(
            ui.app.threads.items.as_slice(),
            &[
                thread.clone(),
                HarnessThread {
                    id: "thread-2".to_owned(),
                    ..test_thread()
                },
            ]
        );
        assert!(ui.app.threads.status.is_none());

        let request = key(KeyCode::Char('d'));
        ui.execute_thread_action(
            ui.thread_action_for_event(&request).unwrap(),
            &harness,
            &mut terminal,
        )
        .await
        .unwrap();
        let confirm = key(KeyCode::Char('y'));
        assert!(ui.is_thread_action_event(&confirm));
        ui.execute_thread_action(
            ui.thread_action_for_event(&confirm).unwrap(),
            &harness,
            &mut terminal,
        )
        .await
        .unwrap();

        assert_eq!(
            ui.app.threads.items,
            [HarnessThread {
                id: "thread-2".to_owned(),
                ..test_thread()
            }]
        );
        assert_eq!(
            &*harness.deleted_threads.lock().unwrap(),
            &[(std::env::temp_dir(), thread_id)]
        );
    }

    #[tokio::test]
    async fn deleting_an_open_thread_can_be_confirmed() {
        let thread = test_thread();
        let thread_id = thread.id.clone();
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(thread.clone());
        ui.app.conversation.open(thread.clone(), Vec::new());

        dispatch(&mut ui, key(KeyCode::Char('d')), &harness).await;

        assert!(ui.threads.pending_delete.is_some());
        dispatch(&mut ui, key(KeyCode::Char('y')), &harness).await;
        assert!(ui.threads.pending_delete.is_none());
        assert!(!ui.app.conversation.is_thread_open(&thread));
        assert_eq!(ui.app.threads.items, []);
        assert_eq!(
            &*harness.deleted_threads.lock().unwrap(),
            &[(std::env::temp_dir(), thread_id)]
        );
    }

    #[test]
    fn thread_screen_lists_threads_without_a_footer() {
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(test_thread());
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(text.contains("Threads"));
        assert!(text.contains("Test thread"));
        assert!(!text.contains("select"));
        assert!(!text.contains("enter open"));
        assert!(!text.contains("new thread"));
        assert!(!text.contains("ctrl+c quit"));
        assert!(!text.contains("Ask Codex"));
        assert!(!text.contains("shift+enter"));
    }

    #[test]
    fn running_label_is_parenthesized_and_right_aligned() {
        let thread = test_thread();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(thread.clone());
        ui.app.conversation.open(thread, Vec::new());

        let (_event_tx, events) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _) = mpsc::channel(1);
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            events,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));

        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let row = (0..60)
            .map(|x| terminal.backend().buffer()[(x, 2)].symbol())
            .collect::<String>();

        assert_eq!(
            row,
            format!("  › Test thread{}(Running)", " ".repeat(60 - 4 - 11 - 9))
        );
    }

    #[tokio::test]
    async fn unread_label_survives_ctrl_c_and_menu_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/unread-threads.json");
        let harness = TestHarness::default();
        let thread = test_thread();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app
            .conversation
            .load_unread_thread_store(path.clone())
            .unwrap();
        ui.app.open_created_thread(thread.clone());
        ui.open_conversation();
        ui.app.submit_prompt("work".to_owned(), &harness).await;
        ui.show_threads();
        ui.apply_run_update(Some(t2code_harness::RunEvent::Finished(
            t2code_harness::RunOutcome::Succeeded,
        )));
        assert!(
            ui.app
                .conversation
                .take_unread_thread_store_error()
                .is_none()
        );
        assert!(path.exists());
        dispatch(
            &mut ui,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            )),
            &harness,
        )
        .await;
        assert!(
            ui.handle_terminal_event(
                Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL
                )),
                &harness
            )
            .await
            .is_break()
        );
        ui.app.shutdown().await;
        drop(ui);

        let mut reopened = Tui::new(std::env::temp_dir(), "Test");
        reopened
            .app
            .conversation
            .load_unread_thread_store(path)
            .unwrap();
        reopened.refresh_threads(&harness).await;
        assert!(
            reopened
                .app
                .conversation
                .thread_has_unread_completion(&thread)
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| crate::draw(frame, &reopened))
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .contains("(Unread)")
        );
    }

    #[tokio::test]
    async fn unread_completion_is_blue_and_clears_when_opened() {
        let thread = test_thread();
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.open_created_thread(thread.clone());
        assert!(!ui.app.conversation.thread_has_unread_completion(&thread));
        ui.app.submit_prompt("work".to_owned(), &harness).await;
        ui.apply_run_update(Some(t2code_harness::RunEvent::Finished(
            t2code_harness::RunOutcome::Succeeded,
        )));
        // The focused thread can finish while the threads menu is visible.
        ui.complete_thread_refresh(Ok(vec![thread.clone()]));
        assert!(ui.app.conversation.thread_has_unread_completion(&thread));

        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = (0..60).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert_eq!(
            row,
            format!("  › Test thread{}(Unread)", " ".repeat(60 - 4 - 11 - 8))
        );
        for x in 52..60 {
            assert_eq!(buffer[(x, 2)].fg, Color::Blue);
        }

        ui.execute_thread_action_without_redraw(ThreadAction::Open(thread.clone()), &harness)
            .await;
        ui.show_threads();
        assert!(!ui.app.conversation.thread_has_unread_completion(&thread));
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        assert!(
            !terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .contains("(Unread)")
        );
    }

    #[tokio::test]
    async fn completion_is_unread_only_when_its_conversation_is_hidden() {
        let harness = TestHarness::default();
        for viewing_completed_thread in [true, false] {
            let thread = test_thread();
            let mut ui = Tui::new(std::env::temp_dir(), "Test");
            ui.app.open_created_thread(thread.clone());
            ui.open_conversation();
            ui.app.submit_prompt("work".to_owned(), &harness).await;
            let session_id = ui.app.conversation.focused_id().unwrap();
            if !viewing_completed_thread {
                let other = HarnessThread {
                    id: "other".to_owned(),
                    ..thread.clone()
                };
                ui.app.open_created_thread(other);
                ui.open_conversation();
            }
            ui.apply_session_run_update(t2code_app::conversation::RunUpdate {
                session_id,
                event: Some(t2code_harness::RunEvent::Finished(
                    t2code_harness::RunOutcome::Succeeded,
                )),
            });
            assert_eq!(
                ui.app.conversation.thread_has_unread_completion(&thread),
                !viewing_completed_thread
            );
            if !viewing_completed_thread {
                ui.app.conversation.focus_thread(&thread);
                ui.app.submit_prompt("more work".to_owned(), &harness).await;
                assert!(ui.app.conversation.thread_is_running(&thread));
                assert!(!ui.app.conversation.thread_has_unread_completion(&thread));
            }
        }
    }

    #[test]
    fn thread_list_groups_directories_with_a_blank_line_between_groups() {
        use std::path::PathBuf;

        let first_directory = PathBuf::from("work").join("first");
        let second_directory = PathBuf::from("work").join("second");
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items = vec![
            HarnessThread {
                id: "first-1".to_owned(),
                name: Some("First one".to_owned()),
                preview: String::new(),
                working_dir: Some(first_directory.clone()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
            HarnessThread {
                id: "second".to_owned(),
                name: Some("Second directory".to_owned()),
                preview: String::new(),
                working_dir: Some(second_directory.clone()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
            HarnessThread {
                id: "first-2".to_owned(),
                name: Some("First two".to_owned()),
                preview: String::new(),
                working_dir: Some(first_directory.clone()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
        ];

        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let rows = (0..12)
            .map(|y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();

        assert_eq!(rows[1], first_directory.display().to_string());
        assert!(rows[2].contains("First one"));
        assert!(rows[3].contains("First two"));
        assert!(rows[4].is_empty());
        assert_eq!(rows[5], second_directory.display().to_string());
        assert!(rows[6].contains("Second directory"));
    }

    #[test]
    fn thread_list_shortens_home_directory() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let directory = std::path::PathBuf::from(home).join("projects/t2code");
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("Test thread".to_owned()),
            preview: String::new(),
            working_dir: Some(directory),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let row = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 1)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned();

        assert_eq!(row, "~/projects/t2code");
    }

    #[test]
    fn long_thread_titles_use_ellipsis_without_wrapping() {
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("I traced Ghostty. named".to_owned()),
            preview: String::new(),
            working_dir: Some(std::path::PathBuf::from("x")),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        });
        let mut terminal = Terminal::new(TestBackend::new(13, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let row_text = |row| {
            (0..13)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert_eq!(row_text(2), "  › I trac...");
        assert!(row_text(3).is_empty());
    }

    #[test]
    fn thread_status_is_separate_from_the_list_and_errors_are_red() {
        use ratatui::style::Color;

        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.status = Some(ThreadStatus::error("Could not load threads"));
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let status_y = 7;
        let status_text = (0..80)
            .map(|x| buffer[(x, status_y)].symbol())
            .collect::<String>();
        assert!(status_text.starts_with("Could not load threads"));
        assert_eq!(buffer[(0, status_y)].fg, Color::Red);
        let list_text = (0..80).map(|x| buffer[(x, 1)].symbol()).collect::<String>();
        assert!(list_text.starts_with("No threads"));
        assert!(!list_text.contains("Could not load threads"));

        ui.app.threads.status = Some(ThreadStatus::error(
            t2code_harness::HarnessError::ThreadInUse.to_string(),
        ));
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let status_text = (0..80)
            .map(|x| buffer[(x, status_y)].symbol())
            .collect::<String>();
        assert_eq!(
            status_text.trim_end(),
            "This conversation is already open in another session."
        );
        assert_eq!(buffer[(0, status_y)].fg, Color::Red);
    }

    #[test]
    fn thread_loading_status_uses_the_conversation_spinner() {
        use ratatui::style::Color;

        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.status = Some(ThreadStatus::info("Opening Test thread"));
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let status_text = (0..80).map(|x| buffer[(x, 7)].symbol()).collect::<String>();
        assert!(status_text.starts_with("⠋ Opening Test thread"));
        assert_eq!(buffer[(0, 7)].fg, Color::Cyan);
    }

    #[tokio::test]
    async fn slow_thread_operation_redraws_the_list_with_a_spinner() {
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.app.threads.items.push(test_thread());
        ui.app.threads.status = Some(ThreadStatus::info("Opening Test thread"));
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();

        ui.wait_for_future_with_redraw(&mut terminal, async {
            tokio::time::sleep(std::time::Duration::from_millis(260)).await;
        })
        .await
        .unwrap();

        let buffer = terminal.backend().buffer();
        let status_text = (0..80).map(|x| buffer[(x, 7)].symbol()).collect::<String>();
        assert!(status_text.contains("Opening Test thread"));
        assert!(
            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                .iter()
                .any(|spinner| status_text.starts_with(spinner))
        );
        let list_text = (0..80).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(list_text.contains("Test thread"));
    }
}
