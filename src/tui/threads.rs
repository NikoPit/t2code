use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Paragraph, Wrap},
};

use crate::app::App;
use crate::harness::HarnessThread;

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(if app.threads.status.is_some() { 1 } else { 0 }),
        ])
        .split(frame.area());

    frame.render_widget(
        Paragraph::new("Threads").style(Style::default().add_modifier(Modifier::BOLD)),
        areas[0],
    );

    let mut groups = Vec::<(Option<std::path::PathBuf>, Vec<usize>)>::new();
    for (index, thread) in app.threads.items.iter().enumerate() {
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
        lines.push(Line::from(Span::styled(
            heading,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )));

        for index in thread_indices {
            let thread = &app.threads.items[index];
            let selected = index == app.threads.selected;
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
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(if selected { "› " } else { "  " }, marker_style),
                Span::styled(title.to_owned(), title_style),
            ]));
        }
        if group_index + 1 < group_count {
            lines.push(Line::default());
        }
    }

    if app.threads.items.is_empty() {
        lines.push(Line::from(Span::styled(
            "No threads",
            Style::default().fg(Color::DarkGray),
        )));
    }

    let offset = selected_row
        .saturating_add(1)
        .saturating_sub(areas[1].height as usize);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .scroll((offset.min(u16::MAX as usize) as u16, 0))
            .wrap(Wrap { trim: false }),
        areas[1],
    );
    if let Some(status) = &app.threads.status {
        super::status::draw(frame, areas[2], status);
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
