use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::Paragraph,
};

use crate::app::App;
use crate::harness::HarnessThread;

use super::wrapping::wrap_with_indent;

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
        let heading_style = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD);
        for line in wrap_with_indent(&heading, areas[1].width, "", "") {
            lines.push(Line::from(Span::styled(line, heading_style)));
        }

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
            let marker = if selected { "› " } else { "  " };
            let initial_indent = format!("  {marker}");
            let continuation_indent = "    ";
            let mut first_line = true;
            for title_line in title.lines() {
                let indent = if first_line {
                    initial_indent.as_str()
                } else {
                    continuation_indent
                };
                for (wrapped_index, wrapped_line) in
                    wrap_with_indent(title_line, areas[1].width, indent, continuation_indent)
                        .into_iter()
                        .enumerate()
                {
                    let line_indent = if wrapped_index == 0 {
                        indent
                    } else {
                        continuation_indent
                    };
                    let content = wrapped_line
                        .strip_prefix(line_indent)
                        .unwrap_or(&wrapped_line);
                    let mut spans = Vec::new();
                    if first_line && wrapped_index == 0 {
                        spans.push(Span::raw("  "));
                        spans.push(Span::styled(marker, marker_style));
                    } else {
                        spans.push(Span::raw(line_indent.to_owned()));
                    }
                    spans.push(Span::styled(content.to_owned(), title_style));
                    lines.push(Line::from(spans));
                    first_line = false;
                }
            }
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
        Paragraph::new(Text::from(lines)).scroll((offset.min(u16::MAX as usize) as u16, 0)),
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
