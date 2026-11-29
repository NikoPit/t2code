use crossterm::event::{Event, KeyCode, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use crate::app::threads::Threads;
use crate::harness::{Harness, HarnessThread};

use super::wrapping::{truncate_with_ellipsis, wrap_with_indent};
use super::{Screen, Tui};

#[derive(Default)]
pub(super) struct ThreadListView {
    pub(super) selected: usize,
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

    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, threads: &Threads) {
        let areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(if threads.status.is_some() { 1 } else { 0 }),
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
                .map(|path| path.display().to_string())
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
                let title = thread_title(thread);
                let title_style = if selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let marker = if selected { "› " } else { "  " };
                let initial_indent = format!("  {marker}");
                let title_width = areas[1]
                    .width
                    .saturating_sub(UnicodeWidthStr::width(initial_indent.as_str()) as u16);
                let title =
                    truncate_with_ellipsis(title.lines().next().unwrap_or_default(), title_width);
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(marker, marker_style),
                    Span::styled(title, title_style),
                ]));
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
        if let Some(status) = &threads.status {
            super::status::draw(frame, areas[2], status);
        }
    }
}

impl Tui {
    pub(super) fn selected_thread(&self) -> Option<&HarnessThread> {
        self.app.threads.items.get(self.threads.selected)
    }

    pub(super) async fn refresh_threads(&mut self, harness: &impl Harness) {
        let selected_id = self
            .app
            .conversation
            .current_thread
            .as_ref()
            .map(|thread| thread.id.clone())
            .or_else(|| self.selected_thread().map(|thread| thread.id.clone()));
        if self.app.refresh_threads(harness).await {
            self.threads.selected = selected_id
                .and_then(|id| {
                    self.app
                        .threads
                        .items
                        .iter()
                        .position(|thread| thread.id == id)
                })
                .unwrap_or_else(|| {
                    self.threads
                        .selected
                        .min(self.app.threads.items.len().saturating_sub(1))
                });
        }
    }

    pub(super) async fn show_threads(&mut self, harness: &impl Harness) {
        self.screen = Screen::Threads;
        self.refresh_threads(harness).await;
    }

    pub(super) async fn handle_threads_event(&mut self, event: Event, harness: &impl Harness) {
        let key = match event {
            Event::Key(key) => key,
            Event::Mouse(mouse) => {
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
        match key.code {
            KeyCode::Up => self.threads.move_selection_up(),
            KeyCode::Down => self
                .threads
                .move_selection_down(self.app.threads.items.len()),
            KeyCode::Enter => {
                if let Some(thread) = self.selected_thread().cloned()
                    && self.app.open_thread(thread, harness).await.is_ok()
                {
                    self.open_conversation();
                }
            }
            KeyCode::Char('n') if self.app.create_thread(harness).await.is_ok() => {
                self.open_conversation();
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
