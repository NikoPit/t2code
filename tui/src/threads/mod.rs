use crossterm::event::{Event, KeyCode};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use std::{cmp::Reverse, path::PathBuf};
use unicode_width::UnicodeWidthStr;

use t2code_app::{App, WorktreeMode, conversation::ThreadState};
#[cfg(test)]
use t2code_harness::HarnessId;
use t2code_harness::HarnessThread;

use super::wrapping::{display_path, truncate_with_ellipsis, wrap_with_indent};
use crate::{
    effects::Effect,
    keys::{self, Binding, Key},
    overlay::{Outcome, Overlay, OverlayContext},
};

#[derive(Debug, PartialEq)]
pub(super) enum ThreadAction {
    Create,
    ToggleWorktrees,
    Open(HarnessThread),
    RequestArchive(HarnessThread),
    Archive(HarnessThread),
    CancelArchive,
}

pub(crate) mod actions;
pub(crate) mod models;

#[cfg(test)]
use crate::{Screen, Tui};
#[cfg(test)]
use crossterm::event::{KeyEventKind, MouseEventKind};

struct ThreadSearch {
    query: String,
    previous_selection: Option<HarnessThread>,
}

#[derive(Default)]
pub(super) struct ThreadListView {
    // Position in the displayed directory groups, not in the backing thread list.
    pub(super) selected: usize,
    pub(super) pending_archive: Option<HarnessThread>,
    pub(super) models: models::ModelPickerView,
    /// Shows threads beyond the per-directory limit.
    pub(super) show_all: bool,
    search: Option<ThreadSearch>,
}

impl ThreadListView {
    pub(super) fn is_searching(&self) -> bool {
        self.search.is_some()
    }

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
        app: &App,
        spinner_frame: usize,
        hide_operation: bool,
    ) {
        let threads = app.threads();
        let conversations = app.conversation();
        let areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(frame.area());

        let mut header = vec![Span::styled(
            "Threads",
            Style::default().add_modifier(Modifier::BOLD),
        )];
        if !hide_operation && let Some(operation) = threads.active_operation() {
            let title_width = UnicodeWidthStr::width("Threads") as u16;
            let spinner = super::spinner_glyph(spinner_frame);
            let spinner_width = UnicodeWidthStr::width(spinner) as u16;
            let available = areas[0].width.saturating_sub(title_width + 2);
            if available > spinner_width + 1 {
                let label = truncate_with_ellipsis(
                    &operation.label(),
                    available.saturating_sub(spinner_width + 1),
                );
                let label_width = UnicodeWidthStr::width(label.as_str()) as u16;
                let spacer_width = areas[0]
                    .width
                    .saturating_sub(title_width + label_width + 1 + spinner_width);
                header.extend([
                    Span::raw(" ".repeat(spacer_width as usize)),
                    Span::styled(label, Style::default().fg(Color::DarkGray)),
                    Span::raw(" "),
                    Span::styled(spinner, Style::default().fg(Color::Cyan)),
                ]);
            } else if available >= spinner_width {
                let spacer_width = areas[0].width.saturating_sub(title_width + spinner_width);
                header.extend([
                    Span::raw(" ".repeat(spacer_width as usize)),
                    Span::styled(spinner, Style::default().fg(Color::Cyan)),
                ]);
            }
        }
        frame.render_widget(Paragraph::new(Line::from(header)), areas[0]);

        let groups = thread_groups(app, self);
        let selected_index = groups
            .iter()
            .flat_map(|group| &group.threads)
            .nth(self.selected)
            .copied();
        let mut lines = Vec::new();
        let mut selected_row = 0;
        let group_count = groups.len();
        for (group_index, group) in groups.into_iter().enumerate() {
            let heading = group
                .directory
                .as_deref()
                .map(display_path)
                .unwrap_or_else(|| "Unknown working directory".to_owned());
            let heading_style = Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD);
            for line in wrap_with_indent(&heading, areas[1].width, "", "") {
                lines.push(Line::from(Span::styled(line, heading_style)));
            }

            for index in group.threads {
                let thread = &threads.items[index];
                let selected = Some(index) == selected_index;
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
                let status = match conversations.thread_state(thread) {
                    ThreadState::WaitingForInput => Some(("(Waiting for input)", Color::Yellow)),
                    ThreadState::WaitingForApproval => {
                        Some(("(Waiting for approval)", Color::Yellow))
                    }
                    ThreadState::Unread => Some(("(Unread)", Color::Blue)),
                    ThreadState::Running => Some(("(Running)", Color::Green)),
                    ThreadState::Idle => None,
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
                let title = truncate_with_ellipsis(thread.title(), title_width);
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
                    let label_style = if selected {
                        Style::default().fg(color).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(color)
                    };
                    row.push(Span::styled(label, label_style));
                }
                lines.push(Line::from(row));
            }
            if group.overflow > 0 {
                lines.push(overflow_line(group.overflow, self.show_all));
            }
            if group_index + 1 < group_count {
                lines.push(Line::default());
            }
        }

        if lines.is_empty() {
            let message = if self.is_searching() {
                "No matches"
            } else {
                "No threads"
            };
            lines.push(Line::from(Span::styled(
                message,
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
        if let Some(search) = &self.search {
            draw_search_prompt(frame, areas[2], &search.query);
        } else {
            self.draw_footer(frame, areas[2], app);
        }
    }

    fn draw_footer(&self, frame: &mut ratatui::Frame<'_>, area: Rect, app: &App) {
        let muted = Style::default().fg(Color::DarkGray);
        let label = Style::default().fg(Color::Gray);
        let shortcut = muted;
        let shortcut_key = shortcut.add_modifier(Modifier::BOLD);
        let emphasis = Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD);
        let (state, style) = match app.worktree_mode() {
            WorktreeMode::Unavailable => ("unavailable", muted),
            WorktreeMode::Off => ("off", emphasis),
            WorktreeMode::On => ("on", emphasis),
        };
        let mut worktree = vec![Span::styled("Worktree ", label), Span::styled(state, style)];
        if app.worktree_mode() != WorktreeMode::Unavailable {
            worktree.extend([
                Span::styled(" [", shortcut),
                Span::styled("w", shortcut_key),
                Span::styled("]", shortcut),
            ]);
        }
        super::footer::draw_split(
            frame,
            area,
            0,
            [self
                .models
                .footer(app.new_thread_harness_id(), app.new_thread_settings())],
            [
                Line::from(worktree),
                Line::from(Span::styled(display_path(app.working_dir()), label)),
            ],
        );
    }
}

fn draw_search_prompt(frame: &mut ratatui::Frame<'_>, area: Rect, query: &str) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let prompt = format!("/{query}");
    let width = prompt.width();
    let last_column = area.width.saturating_sub(1);
    let offset = width
        .saturating_sub(last_column as usize)
        .min(u16::MAX as usize) as u16;
    frame.render_widget(Paragraph::new(prompt.as_str()).scroll((0, offset)), area);
    let cursor = width
        .saturating_sub(offset as usize)
        .min(last_column as usize) as u16;
    frame.set_cursor_position((area.x + cursor, area.y));
}

struct ThreadGroup {
    directory: Option<PathBuf>,
    /// Indices into the backing thread list, in display order.
    threads: Vec<usize>,
    /// Threads beyond the per-directory limit, hidden unless all threads are shown.
    overflow: usize,
}

fn thread_groups(app: &App, view: &ThreadListView) -> Vec<ThreadGroup> {
    let query = view
        .search
        .as_ref()
        .map_or("", |search| search.query.trim())
        .to_lowercase();
    let mut groups = Vec::<(Option<PathBuf>, Vec<usize>)>::new();
    let mut indices = (0..app.threads().items().len()).collect::<Vec<_>>();
    indices.sort_by_key(|index| {
        let thread = &app.threads().items()[*index];
        let state_priority = match app.conversation().thread_state(thread) {
            ThreadState::WaitingForApproval => 0,
            ThreadState::Unread => 1,
            ThreadState::Running => 2,
            ThreadState::WaitingForInput | ThreadState::Idle => 3,
        };
        (state_priority, Reverse(thread.updated_at))
    });
    for index in indices {
        let thread = &app.threads().items()[index];
        if !query.is_empty()
            && !thread.title().to_lowercase().contains(&query)
            && !thread.preview.to_lowercase().contains(&query)
        {
            continue;
        }
        let directory = thread.working_dir.as_ref().map(|directory| {
            app.worktree_source_directory(directory)
                .unwrap_or_else(|| directory.clone())
        });
        if let Some((_, indices)) = groups.iter_mut().find(|(path, _)| *path == directory) {
            indices.push(index);
        } else {
            groups.push((directory, vec![index]));
        }
    }

    let source = app.worktree_source_directory(app.working_dir());
    let current = source.as_deref().unwrap_or(app.working_dir());
    if let Some(index) = groups
        .iter()
        .position(|(path, _)| path.as_deref() == Some(current))
    {
        groups[..=index].rotate_right(1);
    }

    let limit = app.config().threads_per_directory;
    groups
        .into_iter()
        .map(|(directory, indices)| {
            if !query.is_empty() {
                return ThreadGroup {
                    directory,
                    threads: indices,
                    overflow: 0,
                };
            }
            let mut threads = Vec::new();
            let mut overflow = 0;
            let mut shown = 0;
            for index in indices {
                if always_shown(app, &app.threads().items()[index]) {
                    threads.push(index);
                } else if limit == 0 || shown < limit {
                    shown += 1;
                    threads.push(index);
                } else {
                    overflow += 1;
                    if view.show_all {
                        threads.push(index);
                    }
                }
            }
            ThreadGroup {
                directory,
                threads,
                overflow,
            }
        })
        .collect()
}

/// Threads that need attention or are focused never collapse.
fn always_shown(app: &App, thread: &HarnessThread) -> bool {
    let conversations = app.conversation();
    conversations.thread_is_running(thread)
        || conversations.thread_has_unread_completion(thread)
        || conversations
            .focused_session()
            .and_then(|session| session.current_thread.as_ref())
            .is_some_and(|current| current.same_thread(thread))
}

fn displayed_threads<'a>(
    app: &'a App,
    view: &ThreadListView,
) -> impl Iterator<Item = &'a HarnessThread> + use<'a> {
    thread_groups(app, view)
        .into_iter()
        .flat_map(|group| group.threads)
        .map(|index| &app.threads().items()[index])
}

fn overflow_line(overflow: usize, show_all: bool) -> Line<'static> {
    let muted = Style::default().fg(Color::DarkGray);
    let label = if show_all {
        "Show fewer".to_owned()
    } else {
        let noun = if overflow == 1 { "thread" } else { "threads" };
        format!("+ {overflow} more {noun}")
    };
    Line::from(vec![
        Span::styled(format!("    {label} ["), muted),
        Span::styled("f", muted.add_modifier(Modifier::BOLD)),
        Span::styled("]", muted),
    ])
}

fn draw_archive_confirmation(frame: &mut ratatui::Frame<'_>, area: Rect, thread: &HarnessThread) {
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
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(dialog);
    frame.render_widget(block, dialog);

    let title_width = inner.width.saturating_sub(10);
    let title = truncate_with_ellipsis(thread.title(), title_width);
    let prompt = Line::from(vec![
        Span::raw("Archive "),
        Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("?"),
    ]);
    let actions = Line::from(vec![
        Span::styled(
            "y",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Archive    ", Style::default().fg(Color::Yellow)),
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

/// The confirmation that asks before a thread is archived.
///
/// It is drawn centred over the whole frame and owns every event while it asks, so the thread
/// menu behind it cannot act on the same key.
pub(crate) struct ArchiveOverlay;

/// What a key asks of the archive confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveIntent {
    Archive,
    /// Closes the confirmation without archiving.
    Cancel,
}

/// The archive confirmation's keys. It reads no state, so its bindings share the unit context.
const ARCHIVE_BINDINGS: &[Binding<ArchiveIntent, ()>] = &[
    Binding::new(Key::plain(KeyCode::Char('y')), ArchiveIntent::Archive),
    Binding::new(Key::plain(KeyCode::Char('Y')), ArchiveIntent::Archive),
    Binding::new(Key::AnyModifiers(KeyCode::Esc), ArchiveIntent::Cancel),
];

impl Overlay for ArchiveOverlay {
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome {
        let Some(thread) = ctx.threads.pending_archive.clone() else {
            return Outcome::Ignored;
        };
        let Event::Key(key) = event else {
            // Scrolling would move the selection away from the thread that is asked about,
            // and a paste would land in the search box.
            return Outcome::Consumed;
        };
        let effect = match keys::resolve(ARCHIVE_BINDINGS, *key, &()) {
            Some(ArchiveIntent::Archive) => {
                Some(Effect::ThreadAction(ThreadAction::Archive(thread)))
            }
            Some(ArchiveIntent::Cancel) => Some(Effect::ThreadAction(ThreadAction::CancelArchive)),
            None => None,
        };
        ctx.effects.extend(effect);
        Outcome::Consumed
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect, ctx: &mut OverlayContext<'_>) {
        if let Some(thread) = &ctx.threads.pending_archive {
            draw_archive_confirmation(frame, area, thread);
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::effects::{Effect, InputContext};
    use crate::test_support::{
        dispatch, dispatch_quit, key, mouse_scroll, test_harnesses, test_refresh_results,
    };
    use crossterm::event::{Event, KeyEvent, KeyModifiers};
    use futures_util::stream;
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_app::test_support::{focused_session_mut, git_repository, threads_mut};
    use t2code_harness::{
        SessionHandle,
        test_support::{TestHarness, test_thread},
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn w_toggles_worktree_mode_on_press_without_modifiers_and_outside_dialogs() {
        let repository = git_repository();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            repository.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 6)).unwrap();
        assert_eq!(ui.app.worktree_mode(), WorktreeMode::Off);
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        assert_eq!(ui.app.worktree_mode(), WorktreeMode::On);
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let footer = (0..100)
            .map(|x| terminal.backend().buffer()[(x, 5)].symbol())
            .collect::<String>();
        assert!(footer.contains("Worktree on [w]"));
        let model_key = footer.find("[m]").unwrap() as u16 + 1;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(model_key, 5)].fg, Color::DarkGray);
        assert!(buffer[(model_key, 5)].modifier.contains(Modifier::BOLD));
        let start = UnicodeWidthStr::width(&footer[..footer.find("Worktree").unwrap()]) as u16;
        assert_eq!(buffer[(start + 12, 5)].fg, Color::DarkGray);
        assert!(!buffer[(start + 12, 5)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(start + 13, 5)].fg, Color::DarkGray);
        assert!(buffer[(start + 13, 5)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(start + 14, 5)].fg, Color::DarkGray);
        assert!(!buffer[(start + 14, 5)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(start + 9, 5)].fg, Color::White);
        assert!(buffer[(start + 9, 5)].modifier.contains(Modifier::BOLD));

        for event in [
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('w'),
                KeyModifiers::CONTROL,
            )),
            Event::Key(crossterm::event::KeyEvent::new_with_kind(
                KeyCode::Char('w'),
                KeyModifiers::empty(),
                KeyEventKind::Repeat,
            )),
            Event::Key(crossterm::event::KeyEvent::new_with_kind(
                KeyCode::Char('w'),
                KeyModifiers::empty(),
                KeyEventKind::Release,
            )),
        ] {
            dispatch(&mut ui, event, &harness).await;
            assert_eq!(ui.app.worktree_mode(), WorktreeMode::On);
        }
        ui.threads.pending_archive = Some(test_thread());
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        assert_eq!(ui.app.worktree_mode(), WorktreeMode::On);
        ui.threads.pending_archive = None;
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        assert_eq!(ui.app.worktree_mode(), WorktreeMode::Off);
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let footer = (0..100)
            .map(|x| terminal.backend().buffer()[(x, 5)].symbol())
            .collect::<String>();
        assert!(footer.contains("Worktree off [w]"));
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(start + 9, 5)].fg, Color::White);
        assert!(buffer[(start + 9, 5)].modifier.contains(Modifier::BOLD));
    }

    #[tokio::test]
    async fn thread_creation_opens_the_thread_in_a_worktree() {
        let repository = git_repository();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            repository.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        assert_eq!(ui.screen, Screen::Conversation);
        let thread = ui
            .app
            .conversation()
            .focused_session()
            .unwrap()
            .current_thread
            .as_ref()
            .unwrap();
        let worktree = thread.working_dir.as_ref().unwrap();
        assert_ne!(worktree, repository.path());
        assert_eq!(
            harness.created_working_dirs.lock().unwrap().as_slice(),
            std::slice::from_ref(worktree)
        );
        assert!(worktree.join("file.txt").is_file());
    }

    #[tokio::test]
    async fn unavailable_and_failed_worktrees_keep_the_thread_menu_open() {
        let harness = TestHarness::default();
        let directory = tempfile::tempdir().unwrap();
        let mut ui = Tui::new(
            directory.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        assert_eq!(ui.app.worktree_mode(), WorktreeMode::Unavailable);
        assert_eq!(ui.toasts.items().len(), 1);
        assert_eq!(ui.toasts.items()[0].kind, crate::toast::ToastKind::Error);
        let repository = git_repository();
        let mut ui = Tui::new(
            repository.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        std::fs::write(repository.path().join(".git/t2code"), "blocked").unwrap();
        dispatch(&mut ui, key(KeyCode::Char('w')), &harness).await;
        ui.run_thread_action(ThreadAction::Create, &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
        assert_eq!(ui.toasts.items().len(), 1);
        assert_eq!(ui.toasts.items()[0].kind, crate::toast::ToastKind::Error);
        assert!(harness.created_working_dirs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn opening_keys_work_after_returning_left_during_a_refresh() {
        let harness = TestHarness::default();
        for code in [KeyCode::Enter, KeyCode::Right, KeyCode::Char('l')] {
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
                let mut ui = crate::test_support::conversation_ui();
                let effects =
                    ui.handle_terminal_event(key(KeyCode::Left), &InputContext::default());
                assert_eq!(effects, [Effect::RefreshThreads]);
                assert_eq!(ui.screen, Screen::Threads);

                let event = Event::Key(crossterm::event::KeyEvent::new_with_kind(
                    code,
                    KeyModifiers::empty(),
                    kind,
                ));
                dispatch(&mut ui, event, &harness).await;
                assert_eq!(ui.screen, Screen::Conversation);

                // A refresh completing after opening must preserve the screen.
                ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![test_thread()])));
                assert_eq!(ui.screen, Screen::Conversation);
            }
        }
        assert!(harness.loaded_threads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn mouse_wheel_moves_thread_selection() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items = (0..6)
            .map(|index| HarnessThread {
                id: format!("thread-{index}"),
                harness_id: HarnessId::from("test"),
                updated_at: None,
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
    async fn navigation_follows_display_order_for_source_and_worktree_threads() {
        let repository = git_repository();
        let source = repository.path().canonicalize().unwrap();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            source.clone(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.app.toggle_worktrees().unwrap();
        let worktree = HarnessThread {
            id: "worktree".to_owned(),
            name: Some("Worktree thread".to_owned()),
            ..ui.app.prepare_thread_creation(&harness).await.unwrap()
        };
        let source_thread = HarnessThread {
            id: "source".to_owned(),
            name: Some("Source thread".to_owned()),
            working_dir: Some(source.clone()),
            ..test_thread()
        };
        let other = HarnessThread {
            id: "other".to_owned(),
            name: Some("Other thread".to_owned()),
            working_dir: Some(source.join("src")),
            ..test_thread()
        };
        ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![
            source_thread.clone(),
            other.clone(),
            worktree.clone(),
        ])));
        let mut terminal = Terminal::new(TestBackend::new(160, 14)).unwrap();

        for (event, expected, expected_row) in [
            (key(KeyCode::Up), "source", 2),
            (key(KeyCode::Down), "worktree", 3),
            (key(KeyCode::Down), "other", 6),
            (key(KeyCode::Down), "other", 6),
            (key(KeyCode::Up), "worktree", 3),
            (key(KeyCode::Char('k')), "source", 2),
            (key(KeyCode::Char('j')), "worktree", 3),
            (mouse_scroll(MouseEventKind::ScrollDown), "other", 6),
            (mouse_scroll(MouseEventKind::ScrollUp), "source", 2),
        ] {
            dispatch(&mut ui, event, &harness).await;
            assert_eq!(ui.selected_thread().unwrap().id, expected);
            terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
            assert_eq!(terminal.backend().buffer()[(2, expected_row)].symbol(), "›");
        }

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(
            harness.loaded_threads.lock().unwrap().last(),
            Some(&(worktree.working_dir.clone().unwrap(), "worktree".to_owned()))
        );
        dispatch(&mut ui, key(KeyCode::Left), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "worktree");
        ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![
            other,
            source_thread,
            worktree,
        ])));
        assert_eq!(ui.selected_thread().unwrap().id, "worktree");
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "source");

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('a')), &harness).await;
        assert_eq!(ui.threads.pending_archive.as_ref().unwrap().id, "worktree");
        dispatch(&mut ui, key(KeyCode::Char('y')), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "other");
        assert!(
            ui.app
                .threads()
                .items()
                .iter()
                .all(|thread| thread.id != "worktree")
        );
    }

    #[tokio::test]
    async fn refresh_reorders_the_open_menu_and_keeps_the_selected_thread() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let first = HarnessThread {
            id: "first".to_owned(),
            updated_at: Some(std::time::UNIX_EPOCH),
            ..test_thread()
        };
        let mut second = HarnessThread {
            id: "second".to_owned(),
            ..test_thread()
        };
        ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![
            first.clone(),
            second.clone(),
        ])));
        second.updated_at = Some(std::time::SystemTime::now());
        ui.app
            .open_loaded_thread(first.clone(), t2code_harness::LoadedThread::default());
        ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![first, second])));
        assert_eq!(ui.selected_thread().unwrap().id, "first");
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "second");

        ui.apply_run_update(Some(t2code_harness::RunEvent::AssistantMessage {
            item_id: "reply".into(),
            text: "Done".to_owned(),
        }));
        assert_eq!(ui.selected_thread().unwrap().id, "second");
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "first");
    }

    #[tokio::test]
    async fn thread_list_orders_status_before_recent_activity_within_worktree_groups() {
        use t2code_harness::{ApprovalRequest, RunEvent, RunOutcome};

        let repository = git_repository();
        let source = repository.path().canonicalize().unwrap();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            source.clone(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.app.toggle_worktrees().unwrap();

        let source_idle = HarnessThread {
            id: "source-idle".to_owned(),
            name: Some("Source idle".to_owned()),
            working_dir: Some(source.clone()),
            ..test_thread()
        };
        let source_unread = HarnessThread {
            id: "source-unread".to_owned(),
            name: Some("Source unread".to_owned()),
            working_dir: Some(source.clone()),
            ..test_thread()
        };
        let worktree_unread = HarnessThread {
            id: "worktree-unread".to_owned(),
            name: Some("Worktree unread".to_owned()),
            ..ui.app.prepare_thread_creation(&harness).await.unwrap()
        };
        let running_dir = source.join("running-dir");
        let running_thread = HarnessThread {
            id: "running-thread".to_owned(),
            name: Some("Running thread".to_owned()),
            working_dir: Some(running_dir.clone()),
            ..test_thread()
        };
        let running_dir_idle = HarnessThread {
            id: "running-dir-idle".to_owned(),
            name: Some("Running dir idle".to_owned()),
            working_dir: Some(running_dir),
            ..test_thread()
        };
        let approval_dir = source.join("approval-dir");
        let approval_thread = HarnessThread {
            id: "approval-thread".to_owned(),
            name: Some("Approval thread".to_owned()),
            working_dir: Some(approval_dir),
            ..test_thread()
        };
        let idle_dir = source.join("idle-dir");
        let idle_thread = HarnessThread {
            id: "idle-thread".to_owned(),
            name: Some("Idle thread".to_owned()),
            working_dir: Some(idle_dir),
            ..test_thread()
        };

        ui.app.open_loaded_thread(
            worktree_unread.clone(),
            t2code_harness::LoadedThread::default(),
        );
        assert!(
            ui.app
                .submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Succeeded)));

        ui.app.open_loaded_thread(
            source_unread.clone(),
            t2code_harness::LoadedThread::default(),
        );
        assert!(
            ui.app
                .submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Succeeded)));

        ui.app.open_loaded_thread(
            running_thread.clone(),
            t2code_harness::LoadedThread::default(),
        );
        assert!(
            ui.app
                .submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        let running_session = ui.app.conversation().focused_id().unwrap();

        ui.app.open_loaded_thread(
            approval_thread.clone(),
            t2code_harness::LoadedThread::default(),
        );
        assert!(
            ui.app
                .submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        ui.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "Run command".to_owned(),
        })));

        let mut listed = vec![
            idle_thread,
            running_dir_idle,
            running_thread,
            source_idle,
            source_unread,
            worktree_unread,
            approval_thread,
        ];
        let now = std::time::SystemTime::now();
        for (thread, seconds) in listed.iter_mut().zip([20, 9, 6, 10, 8, 3, 7]) {
            thread.updated_at = Some(now + std::time::Duration::from_secs(seconds));
        }
        let refresh = || test_refresh_results(Ok(listed.clone()));
        ui.apply_thread_refresh_results(refresh());
        let check_order = |ui: &Tui| {
            let ids = displayed_threads(&ui.app, &ui.threads)
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                ids,
                [
                    "source-unread",
                    "worktree-unread",
                    "source-idle",
                    "approval-thread",
                    "running-thread",
                    "running-dir-idle",
                    "idle-thread",
                ]
            );
        };
        check_order(&ui);
        ui.apply_session_run_update(t2code_app::conversation::RunUpdate {
            session_id: running_session,
            event: Some(RunEvent::ApprovalRequired(ApprovalRequest {
                id: "approval-2".to_owned(),
                description: "Approve running thread".to_owned(),
            })),
        });
        check_order(&ui);
        ui.show_threads();
        ui.apply_thread_refresh_results(refresh());
        check_order(&ui);
    }

    #[tokio::test]
    async fn archiving_a_thread_requires_confirmation_and_can_be_cancelled() {
        let thread = test_thread();
        let thread_id = thread.id.clone();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).active_operation = None;
        threads_mut(&mut ui.app).items.push(thread.clone());
        threads_mut(&mut ui.app).items.push(HarnessThread {
            id: "thread-2".to_owned(),
            ..test_thread()
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();

        dispatch(&mut ui, key(KeyCode::Char('a')), &harness).await;
        assert!(ui.threads.pending_archive.is_some());
        assert!(ui.app.threads().active_operation.is_none());
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let row_text = |row| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
        };
        assert!(row_text(4).contains("Archive Test thread?"));
        assert!(!row_text(4).contains('"'));
        assert!(row_text(5).contains("y Archive    Esc Cancel"));
        assert!(!row_text(5).contains(['[', ']']));
        let buffer = terminal.backend().buffer();
        let confirm_x = (0..80)
            .find(|&x| {
                buffer[(x, 5)].symbol() == "y" && buffer[(x, 5)].style().fg == Some(Color::Yellow)
            })
            .unwrap();
        let confirm_key = buffer[(confirm_x, 5)].style();
        let archive_text = buffer[(confirm_x + 2, 5)].style();
        let cancel_x = (0..80)
            .find(|&x| {
                buffer[(x, 5)].symbol() == "E" && buffer[(x, 5)].style().fg == Some(Color::Gray)
            })
            .unwrap();
        let cancel_key = buffer[(cancel_x, 5)].style();
        let cancel_text = buffer[(cancel_x + 4, 5)].style();
        assert_eq!(confirm_key.fg, Some(Color::Yellow));
        assert_eq!(archive_text.fg, confirm_key.fg);
        assert!(confirm_key.add_modifier.contains(Modifier::BOLD));
        assert!(!confirm_key.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!archive_text.add_modifier.contains(Modifier::BOLD));
        assert!(!archive_text.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(cancel_key.fg, Some(Color::Gray));
        assert_eq!(cancel_text.fg, cancel_key.fg);
        assert!(cancel_key.add_modifier.contains(Modifier::BOLD));
        assert!(!cancel_key.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!cancel_text.add_modifier.contains(Modifier::BOLD));
        assert!(!cancel_text.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!row_text(9).contains("Archive"));
        assert!(harness.archived_threads.lock().unwrap().is_empty());
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        dispatch(
            &mut ui,
            crate::test_support::mouse_scroll(MouseEventKind::ScrollDown),
            &harness,
        )
        .await;
        assert!(ui.threads.pending_archive.as_ref() == Some(&thread));
        assert_eq!(ui.threads.selected, 0);
        assert!(ui.app.threads().active_operation.is_none());
        // The confirmation owns Ctrl+C, so it never arms the quit hint behind it.
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ));
        assert!(!dispatch_quit(&mut ui, quit.clone(), &harness).await);
        assert!(!dispatch_quit(&mut ui, quit, &harness).await);
        assert!(ui.quit_deadline.is_none());
        assert!(ui.threads.pending_archive.as_ref() == Some(&thread));

        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(ui.threads.pending_archive.is_none());
        assert_eq!(
            ui.app.threads().items.as_slice(),
            &[
                thread.clone(),
                HarnessThread {
                    id: "thread-2".to_owned(),
                    ..test_thread()
                },
            ]
        );
        assert!(ui.app.threads().active_operation.is_none());

        dispatch(&mut ui, key(KeyCode::Char('a')), &harness).await;
        assert!(ui.threads.pending_archive.is_some());
        dispatch(&mut ui, key(KeyCode::Char('y')), &harness).await;

        assert_eq!(
            ui.app.threads().items,
            [HarnessThread {
                id: "thread-2".to_owned(),
                ..test_thread()
            }]
        );
        assert_eq!(
            &*harness.archived_threads.lock().unwrap(),
            &[(std::env::temp_dir(), thread_id)]
        );
    }

    #[tokio::test]
    async fn archiving_an_open_thread_can_be_confirmed() {
        let thread = test_thread();
        let thread_id = thread.id.clone();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).active_operation = None;
        threads_mut(&mut ui.app).items.push(thread.clone());
        ui.app
            .open_loaded_thread(thread.clone(), t2code_harness::LoadedThread::default());

        dispatch(&mut ui, key(KeyCode::Char('a')), &harness).await;

        assert!(ui.threads.pending_archive.is_some());
        dispatch(&mut ui, key(KeyCode::Char('y')), &harness).await;
        assert!(ui.threads.pending_archive.is_none());
        assert!(!ui.app.conversation().is_thread_open(&thread));
        assert_eq!(ui.app.threads().items, []);
        assert_eq!(
            &*harness.archived_threads.lock().unwrap(),
            &[(std::env::temp_dir(), thread_id)]
        );
    }

    #[test]
    fn thread_screen_lists_threads_with_worktree_footer() {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items.push(test_thread());
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(text.contains("Threads"));
        assert!(text.contains("Test thread"));
        assert!(text.contains("Worktree unavailable"));
        assert!(!text.contains("select"));
        assert!(!text.contains("enter open"));
        assert!(!text.contains("new thread"));
        assert!(!text.contains("ctrl+c quit"));
        assert!(!text.contains("Ask Codex"));
        assert!(!text.contains("shift+enter"));
    }

    fn numbered_threads(count: usize, working_dir: &std::path::Path) -> Vec<HarnessThread> {
        (0..count)
            .map(|index| HarnessThread {
                id: format!("thread-{index}"),
                name: Some(format!("Thread {index}")),
                working_dir: Some(working_dir.to_owned()),
                ..test_thread()
            })
            .collect()
    }

    fn screen_text(ui: &mut Tui, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| crate::draw(frame, ui)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn thread_search_finds_collapsed_titles_and_previews_and_opens_the_selection() {
        let harness = TestHarness::default();
        let directory = tempfile::tempdir().unwrap();
        let mut ui = Tui::new(
            directory.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let mut threads = numbered_threads(8, directory.path());
        threads[5].name = Some("compiler fix".to_owned());
        threads[6].preview = "Investigate compiler errors".to_owned();
        threads[7].working_dir = Some(directory.path().join("elsewhere"));
        threads_mut(&mut ui.app).items = threads;
        let text = screen_text(&mut ui, 80, 12);
        assert!(!text.last().unwrap().contains("Search [/]"));
        assert!(!text.iter().any(|line| line.contains("compiler fix")));

        dispatch(&mut ui, key(KeyCode::Char('/')), &harness).await;
        dispatch(&mut ui, Event::Paste("COMPILER".to_owned()), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "thread-5");
        let text = screen_text(&mut ui, 80, 12);
        assert_eq!(text.last().unwrap(), "/COMPILER");
        assert!(text.iter().any(|line| line.ends_with("Thread 6")));
        assert!(!text.iter().any(|line| line.contains("elsewhere")));
        assert!(!text.iter().any(|line| line.contains("more threads")));

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "thread-6");
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.screen, Screen::Conversation);
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .unwrap()
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "thread-6"
        );
        dispatch(&mut ui, key(KeyCode::Left), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
        assert!(!ui.threads.is_searching());
        assert_eq!(ui.selected_thread().unwrap().id, "thread-6");
    }

    #[tokio::test]
    async fn thread_search_captures_shortcuts_and_cancel_restores_the_selection() {
        let harness = TestHarness::default();
        let directory = tempfile::tempdir().unwrap();
        let mut ui = Tui::new(
            directory.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let mut threads = numbered_threads(3, directory.path());
        threads[0].name = Some("q".to_owned());
        threads_mut(&mut ui.app).items = threads;
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "thread-1");

        dispatch(&mut ui, key(KeyCode::Char('/')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('q')), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "thread-0");
        for ch in ['d', 'j', 'l', 'm', 'n', 'w', 'a'] {
            dispatch(&mut ui, key(KeyCode::Char(ch)), &harness).await;
        }
        assert!(ui.threads.pending_archive.is_none());
        assert!(!ui.threads.models.is_open());
        assert!(!ui.threads.show_all);
        assert!(harness.created_working_dirs.lock().unwrap().is_empty());
        assert_eq!(screen_text(&mut ui, 80, 10).last().unwrap(), "/qdjlmnwa");
        assert!(ui.selected_thread().is_none());
        assert!(
            screen_text(&mut ui, 80, 10)
                .iter()
                .any(|line| line == "No matches")
        );
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.screen, Screen::Threads);
        for _ in 0..7 {
            dispatch(
                &mut ui,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Backspace,
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat,
                )),
                &harness,
            )
            .await;
        }
        assert_eq!(ui.selected_thread().unwrap().id, "thread-0");
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.threads.is_searching());
        assert_eq!(ui.selected_thread().unwrap().id, "thread-1");
    }

    #[tokio::test]
    async fn threads_beyond_the_directory_limit_collapse_until_f_is_pressed() {
        let harness = TestHarness::default();
        let first = std::path::PathBuf::from("work/first");
        let second = std::path::PathBuf::from("work/second");
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let mut threads = numbered_threads(8, &first);
        threads.push(HarnessThread {
            id: "other".to_owned(),
            name: Some("Other".to_owned()),
            working_dir: Some(second),
            ..test_thread()
        });
        threads_mut(&mut ui.app).items = threads.clone();
        // The focused thread stays visible even beyond the limit.
        ui.app
            .open_loaded_thread(threads[7].clone(), t2code_harness::LoadedThread::default());

        let text = screen_text(&mut ui, 60, 20);
        assert!(text.iter().any(|line| line.ends_with("Thread 4")));
        assert!(!text.iter().any(|line| line.ends_with("Thread 5")));
        assert!(!text.iter().any(|line| line.ends_with("Thread 6")));
        assert!(text.iter().any(|line| line.ends_with("Thread 7")));
        assert!(text.contains(&"    + 2 more threads [f]".to_owned()));
        assert!(text.iter().any(|line| line.ends_with("Other")));

        for _ in 0..10 {
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        }
        assert_eq!(ui.selected_thread().unwrap().id, "other");
        assert_eq!(ui.threads.selected, 6);
        for _ in 0..2 {
            dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        }
        assert_eq!(ui.selected_thread().unwrap().id, "thread-4");

        dispatch(&mut ui, key(KeyCode::Char('f')), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "thread-4");
        let text = screen_text(&mut ui, 60, 20);
        assert!(text.iter().any(|line| line.ends_with("Thread 5")));
        assert!(text.iter().any(|line| line.ends_with("Thread 6")));
        assert!(text.contains(&"    Show fewer [f]".to_owned()));
        assert!(!text.iter().any(|line| line.contains("more threads")));
        for _ in 0..10 {
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        }
        assert_eq!(ui.selected_thread().unwrap().id, "other");

        dispatch(&mut ui, key(KeyCode::Char('f')), &harness).await;
        assert_eq!(ui.selected_thread().unwrap().id, "other");
        assert!(screen_text(&mut ui, 60, 20).contains(&"    + 2 more threads [f]".to_owned()));
    }

    #[test]
    fn a_zero_directory_limit_shows_every_thread() {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config {
                threads_per_directory: 0,
                ..t2code_app::Config::default()
            },
        );
        threads_mut(&mut ui.app).items = numbered_threads(8, &std::env::temp_dir());
        let text = screen_text(&mut ui, 60, 16);
        assert!(text.iter().any(|line| line.ends_with("Thread 7")));
        assert!(!text.iter().any(|line| line.contains("[f]")));
    }

    #[test]
    fn a_single_hidden_thread_uses_the_singular_label() {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items = numbered_threads(6, &std::env::temp_dir());
        let text = screen_text(&mut ui, 60, 16);
        assert!(text.contains(&"    + 1 more thread [f]".to_owned()));
    }

    #[test]
    fn thread_status_labels_are_parenthesized_colored_and_right_aligned() {
        use t2code_harness::{AgentStatus, ApprovalRequest, RunEvent, RunOutcome};

        let thread = HarnessThread {
            working_dir: Some("workspace".into()),
            ..test_thread()
        };
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).active_operation = None;
        threads_mut(&mut ui.app).items.push(thread.clone());
        ui.app
            .open_loaded_thread(thread, t2code_harness::LoadedThread::default());

        let (_event_tx, events) = mpsc::channel(1);
        let (cmd_tx, _commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                events,
                cmd_tx,
                CancellationToken::new(),
            ));
        }

        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        for (event, label, color) in [
            (None, "(Running)", Color::Green),
            (
                Some(RunEvent::ApprovalRequired(ApprovalRequest {
                    id: "approval-1".to_owned(),
                    description: "Run the command".to_owned(),
                })),
                "(Waiting for approval)",
                Color::Yellow,
            ),
            (
                Some(RunEvent::Status(AgentStatus::Working)),
                "(Waiting for approval)",
                Color::Yellow,
            ),
            (
                Some(RunEvent::ApprovalRequired(ApprovalRequest {
                    id: "approval-2".to_owned(),
                    description: "Edit the file".to_owned(),
                })),
                "(Waiting for approval)",
                Color::Yellow,
            ),
            (
                Some(RunEvent::ApprovalResolved {
                    id: "approval-1".to_owned(),
                }),
                "(Waiting for approval)",
                Color::Yellow,
            ),
            (
                Some(RunEvent::ApprovalResolved {
                    id: "approval-2".to_owned(),
                }),
                "(Running)",
                Color::Green,
            ),
            (
                Some(RunEvent::Finished(RunOutcome::Succeeded)),
                "(Unread)",
                Color::Blue,
            ),
        ] {
            if let Some(event) = event {
                ui.apply_run_update(Some(event));
            }
            terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
            let buffer = terminal.backend().buffer();
            let row = (0..60).map(|x| buffer[(x, 2)].symbol()).collect::<String>();

            assert_eq!(
                row,
                format!(
                    "  › Test thread{}{label}",
                    " ".repeat(60 - 4 - 11 - label.len())
                )
            );
            for x in 60 - label.len() as u16..60 {
                assert_eq!(buffer[(x, 2)].fg, color);
                assert!(buffer[(x, 2)].modifier.contains(Modifier::BOLD));
            }
        }
    }

    #[tokio::test]
    async fn unread_label_survives_ctrl_c_and_menu_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/unread-threads.json");
        let harness = TestHarness::default();
        let thread = test_thread();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.app
            .load_unread_thread_store(HarnessId::from("test"), path.clone())
            .unwrap();
        ui.app.open_created_thread(thread.clone());
        ui.open_conversation();
        ui.app
            .submit_prompt("work".to_owned(), Vec::new(), &harness)
            .await
            .unwrap();
        ui.show_threads();
        ui.apply_run_update(Some(t2code_harness::RunEvent::Finished(
            t2code_harness::RunOutcome::Succeeded,
        )));
        assert!(ui.toasts.items().is_empty());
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
        dispatch_quit(
            &mut ui,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            )),
            &harness,
        )
        .await;
        ui.app.shutdown().await;
        drop(ui);

        let mut reopened = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        reopened
            .app
            .load_unread_thread_store(HarnessId::from("test"), path)
            .unwrap();
        reopened.refresh_threads(&harness).await;
        assert!(
            reopened
                .app
                .conversation()
                .thread_has_unread_completion(&thread)
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| crate::draw(frame, &mut reopened))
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
        let thread = HarnessThread {
            working_dir: Some("workspace".into()),
            ..test_thread()
        };
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.app.open_created_thread(thread.clone());
        assert!(!ui.app.conversation().thread_has_unread_completion(&thread));
        ui.app
            .submit_prompt("work".to_owned(), Vec::new(), &harness)
            .await
            .unwrap();
        ui.apply_run_update(Some(t2code_harness::RunEvent::Finished(
            t2code_harness::RunOutcome::Succeeded,
        )));
        // The focused thread can finish while the threads menu is visible.
        ui.apply_thread_refresh_results(test_refresh_results(Ok(vec![thread.clone()])));
        assert!(ui.app.conversation().thread_has_unread_completion(&thread));

        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = (0..60).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert_eq!(
            row,
            format!("  › Test thread{}(Unread)", " ".repeat(60 - 4 - 11 - 8))
        );
        for x in 52..60 {
            assert_eq!(buffer[(x, 2)].fg, Color::Blue);
        }

        ui.run_thread_action(ThreadAction::Open(thread.clone()), &harness)
            .await;
        ui.show_threads();
        assert!(!ui.app.conversation().thread_has_unread_completion(&thread));
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
            let mut ui = Tui::new(
                std::env::temp_dir(),
                test_harnesses(),
                t2code_app::Config::default(),
            );
            ui.app.open_created_thread(thread.clone());
            ui.open_conversation();
            ui.app
                .submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap();
            let session_id = ui.app.conversation().focused_id().unwrap();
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
                ui.app.conversation().thread_has_unread_completion(&thread),
                !viewing_completed_thread
            );
            if !viewing_completed_thread {
                ui.app.focus_thread(&thread);
                ui.app
                    .submit_prompt("more work".to_owned(), Vec::new(), &harness)
                    .await
                    .unwrap();
                assert!(ui.app.conversation().thread_is_running(&thread));
                assert!(!ui.app.conversation().thread_has_unread_completion(&thread));
            }
        }
    }

    #[test]
    fn thread_list_shows_the_current_directory_first_and_separates_groups() {
        use std::path::PathBuf;

        let first_directory = PathBuf::from("work").join("first");
        let second_directory = PathBuf::from("work").join("second");
        let mut ui = Tui::new(
            first_directory.clone(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items = vec![
            HarnessThread {
                id: "first-1".to_owned(),
                harness_id: HarnessId::from("test"),
                updated_at: None,
                name: Some("First one".to_owned()),
                preview: String::new(),
                working_dir: Some(first_directory.clone()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
            HarnessThread {
                id: "second".to_owned(),
                harness_id: HarnessId::from("test"),
                updated_at: None,
                name: Some("Second directory".to_owned()),
                preview: String::new(),
                working_dir: Some(second_directory.clone()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
            HarnessThread {
                id: "first-2".to_owned(),
                harness_id: HarnessId::from("test"),
                updated_at: None,
                name: Some("First two".to_owned()),
                preview: String::new(),
                working_dir: Some(first_directory.clone()),
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
        ];
        threads_mut(&mut ui.app).items.swap(0, 1);

        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items.push(HarnessThread {
            id: "thread-1".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("Test thread".to_owned()),
            preview: String::new(),
            working_dir: Some(directory),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let row = (0..80)
            .map(|x| terminal.backend().buffer()[(x, 1)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned();

        assert_eq!(row, "~/projects/t2code");
    }

    #[test]
    fn long_thread_titles_use_ellipsis_without_wrapping() {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items.push(HarnessThread {
            id: "thread-1".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("I traced Ghostty. named".to_owned()),
            preview: String::new(),
            working_dir: Some(std::path::PathBuf::from("x")),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        });
        let mut terminal = Terminal::new(TestBackend::new(13, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
    fn unnamed_threads_use_a_placeholder_instead_of_the_first_message() {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        let working_dir = std::env::temp_dir();
        threads_mut(&mut ui.app).items = vec![
            HarnessThread {
                id: "thread-1".to_owned(),
                name: None,
                preview: "Fix the compiler error".to_owned(),
                working_dir: Some(working_dir.clone()),
                ..test_thread()
            },
            HarnessThread {
                id: "thread-2".to_owned(),
                name: Some("Named by the harness".to_owned()),
                working_dir: Some(working_dir),
                ..test_thread()
            },
        ];

        let rows = screen_text(&mut ui, 40, 10);
        assert!(rows.iter().any(|row| row.ends_with("› Untitled")));
        assert!(
            rows.iter()
                .any(|row| row.ends_with("  Named by the harness"))
        );
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("Fix the compiler error"))
        );
    }

    #[test]
    fn thread_errors_render_as_a_red_toast_separate_from_the_list() {
        use ratatui::style::Color;

        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).active_operation = None;
        ui.toasts.error("Could not load threads");
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let full_text = (0..8)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(full_text.contains("Could not load threads 🮈"));
        assert!(full_text.contains("No threads"));
        assert_eq!(buffer[(79, 0)].symbol(), "🮈");
        assert_eq!(buffer[(79, 0)].fg, Color::Red);
        let header_prefix = (0..8).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert_eq!(header_prefix, "Threads ");
        let list_prefix = (0..20).map(|x| buffer[(x, 1)].symbol()).collect::<String>();
        assert!(list_prefix.starts_with("No threads"));

        ui.toasts.clear();
        ui.toasts
            .error(t2code_harness::HarnessError::ThreadInUse.to_string());
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let full_text = (0..8)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(full_text.contains("This conversation is already open in another"));
        assert!(full_text.contains("session."));
    }

    #[test]
    fn thread_loading_renders_inline_in_the_header_with_spinner() {
        use ratatui::style::Color;

        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).active_operation =
            Some(t2code_app::threads::ThreadOperation::Opening {
                title: "Test thread".to_owned(),
            });
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let header_text = (0..80).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert_eq!(
            header_text,
            format!(
                "Threads{}Opening Test thread ⠋",
                " ".repeat(80 - "Threads".len() - "Opening Test thread ".len() - 1)
            )
        );
        assert_eq!(buffer[(79, 0)].fg, Color::Cyan);
    }

    #[test]
    fn thread_refresh_with_threads_keeps_the_menu_visible() {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items.push(test_thread());
        ui.app.mark_threads_loading();
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let text = (0..8)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("Threads "));
        assert!(text.contains("Loading threads ⠋"));
        assert!(text.contains("Test thread"));
        assert!(text.contains("Worktree"));
    }

    #[tokio::test]
    async fn thread_keys_are_ignored_while_the_initial_load_is_in_flight() {
        let repository = git_repository();
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            repository.path().to_owned(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.screen = Screen::Loading;

        for character in ['n', 'm', 'w', '/'] {
            dispatch(&mut ui, key(KeyCode::Char(character)), &harness).await;
        }

        assert_eq!(ui.screen, Screen::Loading);
        assert_eq!(ui.app.worktree_mode(), WorktreeMode::Off);
        assert!(!ui.threads.models.is_open());
        assert!(!ui.threads.is_searching());
        assert!(harness.created_settings.lock().unwrap().is_empty());
        dispatch_quit(&mut ui, key(KeyCode::Char('q')), &harness).await;

        ui.finish_thread_refresh(test_refresh_results(Ok(vec![test_thread()])), false);
        assert_eq!(ui.screen, Screen::Threads);
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        assert!(ui.threads.models.is_open());
    }

    #[tokio::test]
    async fn slow_thread_operation_redraws_the_list_with_a_spinner() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items.push(test_thread());
        threads_mut(&mut ui.app).active_operation =
            Some(t2code_app::threads::ThreadOperation::Opening {
                title: "Test thread".to_owned(),
            });
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        let (input_tx, mut input_rx) = mpsc::channel(4);
        let mut input_events = stream::poll_fn(|cx| input_rx.poll_recv(cx));
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let pending: actions::PendingThreadAction<'_> = Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(260)).await;
            let _ = input_tx.send(Ok(quit.clone())).await;
            let _ = input_tx.send(Ok(quit)).await;
            std::future::pending().await
        });

        crate::run_event_loop(
            &mut ui,
            &mut terminal,
            &harness,
            &mut input_events,
            false,
            Vec::new(),
            Some(pending),
        )
        .await
        .unwrap();

        let buffer = terminal.backend().buffer();
        let header_text = (0..80).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert!(
            header_text.contains("Opening Test thread")
                || header_text.contains("Press Ctrl+C again to quit")
        );
        assert!(ui.spinner_frame > 0);
        let list_text = (0..80).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(list_text.contains("Test thread"));
    }

    #[tokio::test]
    async fn a_running_thread_action_keeps_the_thread_list_responsive() {
        let harness = TestHarness::default();
        let second = HarnessThread {
            id: "thread-2".to_owned(),
            name: Some("Second thread".to_owned()),
            ..test_thread()
        };
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        threads_mut(&mut ui.app).items = vec![test_thread(), second];
        threads_mut(&mut ui.app).active_operation =
            Some(t2code_app::threads::ThreadOperation::Creating);
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        let (input_tx, mut input_rx) = mpsc::channel(8);
        // A thread action that never finishes keeps the loop busy.
        let pending: actions::PendingThreadAction<'_> = Box::pin(std::future::pending());
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        for event in [
            key(KeyCode::Down),
            key(KeyCode::Char('n')),
            key(KeyCode::Enter),
            quit.clone(),
            quit,
        ] {
            input_tx.send(Ok(event)).await.unwrap();
        }
        let mut input_events = stream::poll_fn(|cx| input_rx.poll_recv(cx));

        crate::run_event_loop(
            &mut ui,
            &mut terminal,
            &harness,
            &mut input_events,
            false,
            Vec::new(),
            Some(pending),
        )
        .await
        .unwrap();

        // The selection moved and the second Ctrl+C quit while the action was still running.
        assert_eq!(ui.selected_thread().unwrap().id, "thread-2");
        assert_eq!(ui.screen, Screen::Threads);
        // Creating a thread and opening one both declined instead of queueing a second action.
        assert!(harness.created_settings.lock().unwrap().is_empty());
        assert!(harness.loaded_threads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ctrl_c_confirmation_works_during_slow_thread_operations() {
        use futures_util::FutureExt;

        let harness = TestHarness::default();
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let other_key = key(KeyCode::Char('x'));
        let repeat = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Repeat,
        ));
        for inputs in [
            vec![other_key.clone(), quit.clone()],
            vec![quit.clone(), other_key.clone(), quit.clone()],
            vec![quit.clone(), repeat.clone()],
        ] {
            let mut ui = Tui::new(
                std::env::temp_dir(),
                test_harnesses(),
                t2code_app::Config::default(),
            );
            let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
            let (input_tx, mut input_rx) = mpsc::channel(4);
            for event in inputs {
                input_tx.send(Ok(event)).await.unwrap();
            }
            let mut input_events = stream::poll_fn(|cx| input_rx.poll_recv(cx));
            let pending: actions::PendingThreadAction<'_> = Box::pin(std::future::pending());
            let mut operation = Box::pin(crate::run_event_loop(
                &mut ui,
                &mut terminal,
                &harness,
                &mut input_events,
                false,
                Vec::new(),
                Some(pending),
            ));

            assert!(operation.as_mut().now_or_never().is_none());
            input_tx.send(Ok(quit.clone())).await.unwrap();
            operation
                .now_or_never()
                .expect("the second Ctrl+C must interrupt the operation")
                .unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(text.contains("Press Ctrl+C again to quit"));
        }
    }

    #[test]
    fn the_archive_confirmation_takes_y_and_esc() {
        use crossterm::event::KeyEvent;

        let resolve = |key: KeyEvent| keys::resolve(ARCHIVE_BINDINGS, key, &());
        for (code, modifiers, expected) in [
            (
                KeyCode::Char('y'),
                KeyModifiers::NONE,
                Some(ArchiveIntent::Archive),
            ),
            (
                KeyCode::Char('Y'),
                KeyModifiers::NONE,
                Some(ArchiveIntent::Archive),
            ),
            (KeyCode::Char('y'), KeyModifiers::CONTROL, None),
            (
                KeyCode::Esc,
                KeyModifiers::NONE,
                Some(ArchiveIntent::Cancel),
            ),
            (KeyCode::Char('n'), KeyModifiers::NONE, None),
        ] {
            assert_eq!(
                resolve(KeyEvent::new(code, modifiers)),
                expected,
                "{code:?} {modifiers:?}"
            );
        }
    }
}
