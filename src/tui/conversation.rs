use std::path::Path;

use ratatui::{
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};

use crate::app::{App, conversation::EntryKind};
use crate::harness::HarnessThread;

use super::wrapping::wrap_with_indent;

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let conversation = &app.conversation;
    let has_approval = !conversation.approvals.is_empty();
    let status_height = u16::from(conversation.status.is_some());
    let footer_height = 1;
    let max_composer_height = frame
        .area()
        .height
        .saturating_sub(status_height + footer_height + 1);
    let composer_height = if has_approval {
        6.min(max_composer_height)
    } else {
        let input_height = conversation
            .input
            .lines()
            .len()
            .max(1)
            .min(usize::from(u16::MAX - 2)) as u16;
        input_height.saturating_add(2).min(max_composer_height)
    };
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(status_height),
            Constraint::Length(composer_height),
            Constraint::Length(footer_height),
        ])
        .split(frame.area());

    draw_transcript(frame, areas[0], app);
    if let Some(status) = &conversation.status {
        super::status::draw(frame, areas[1], status);
    }
    if let Some(approval) = conversation.approvals.front() {
        frame.render_widget(
            Paragraph::new(format!("Allow once? y / n\n{}", approval.description))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Yellow)),
                ),
            areas[2],
        );
    } else {
        let input_area = areas[2].inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        frame.render_widget(
            Paragraph::new("›").style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(
                input_area.x,
                input_area.y,
                2.min(input_area.width),
                input_area.height,
            ),
        );
        frame.render_widget(
            &conversation.input,
            Rect::new(
                input_area.x.saturating_add(2),
                input_area.y,
                input_area.width.saturating_sub(2),
                input_area.height,
            ),
        );
    }
    let working_dir = conversation
        .current_thread
        .as_ref()
        .and_then(|thread| thread.working_dir.as_deref())
        .unwrap_or(&app.working_dir);
    draw_footer(
        frame,
        areas[3],
        working_dir,
        conversation.current_thread.as_ref(),
    );
}

fn draw_footer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    working_dir: &Path,
    thread: Option<&HarnessThread>,
) {
    let separator = Style::default().fg(Color::DarkGray);
    let value = Style::default().fg(Color::White);
    let thread_name = thread
        .and_then(|thread| thread.name.as_deref())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            thread.and_then(|thread| {
                (!thread.preview.trim().is_empty()).then_some(thread.preview.as_str())
            })
        })
        .unwrap_or("New thread");

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(working_dir.display().to_string(), value),
            Span::styled(" · ", separator),
            Span::styled(thread_name.to_owned(), value),
        ])),
        area,
    );
}

fn draw_transcript(frame: &mut ratatui::Frame<'_>, area: Rect, app: &App) {
    let mut lines = Vec::new();
    for entry in &app.conversation.transcript {
        let marker = match entry.kind {
            EntryKind::User => Some((
                "› ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            EntryKind::Assistant => Some((
                "• ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )),
            EntryKind::Tool => Some(("• ", Style::default().fg(Color::Yellow))),
            EntryKind::System => None,
        };

        let text = strip_ansi_escapes::strip_str(&entry.text);
        let continuation_indent = if marker.is_some() { "  " } else { "" };
        let mut first_line = true;
        for text_line in text.lines() {
            let initial_indent = if first_line {
                marker.map_or("", |(marker, _)| marker)
            } else {
                continuation_indent
            };
            for (wrapped_index, wrapped_line) in
                wrap_with_indent(text_line, area.width, initial_indent, continuation_indent)
                    .into_iter()
                    .enumerate()
            {
                let indent = if wrapped_index == 0 {
                    initial_indent
                } else {
                    continuation_indent
                };
                let content = wrapped_line.strip_prefix(indent).unwrap_or(&wrapped_line);
                let mut spans = Vec::new();
                if first_line && wrapped_index == 0 {
                    if let Some((marker, style)) = marker {
                        spans.push(Span::styled(marker, style));
                    }
                } else if !indent.is_empty() {
                    spans.push(Span::raw(indent));
                }
                spans.push(Span::raw(content.to_owned()));
                lines.push(Line::from(spans));
                first_line = false;
            }
        }
        lines.push(Line::default());
    }
    let paragraph = Paragraph::new(Text::from(lines));
    let total_lines = paragraph.line_count(area.width);
    let max_scroll = total_lines.saturating_sub(area.height as usize);
    let scroll = max_scroll
        .saturating_sub(app.conversation.history_scroll as usize)
        .min(u16::MAX as usize) as u16;
    frame.render_widget(paragraph.scroll((scroll, 0)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_uses_a_grey_dot_between_white_values() {
        use ratatui::{Terminal, backend::TestBackend};

        let working_dir = Path::new("workspace").join("t2code");
        let thread = HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("New thread".to_owned()),
            preview: String::new(),
            working_dir: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| draw_footer(frame, frame.area(), &working_dir, Some(&thread)))
            .unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.starts_with(" workspace/t2code · New thread"));

        let path_width = working_dir.display().to_string().len() as u16;
        assert_eq!(terminal.backend().buffer()[(1, 0)].fg, Color::White);
        assert_eq!(
            terminal.backend().buffer()[(path_width + 2, 0)].symbol(),
            "·"
        );
        assert_eq!(
            terminal.backend().buffer()[(path_width + 2, 0)].fg,
            Color::DarkGray
        );
        assert_eq!(
            terminal.backend().buffer()[(path_width + 4, 0)].fg,
            Color::White
        );
    }
}
