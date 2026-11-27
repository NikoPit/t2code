use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

use crate::app::{App, EntryKind};

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let has_approval = !app.approvals.is_empty();
    let composer_height = if has_approval { 6 } else { 3 };
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(frame.area());

    draw_transcript(frame, areas[0], app);
    if let Some(approval) = app.approvals.front() {
        frame.render_widget(
            Paragraph::new(format!("Allow once? y / n\n{}", approval.description))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Yellow)),
                ),
            areas[1],
        );
    } else {
        frame.render_widget(
            Paragraph::new("›").style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(
                areas[1].x,
                areas[1].y,
                2.min(areas[1].width),
                areas[1].height,
            ),
        );
        frame.render_widget(
            &app.input,
            Rect::new(
                areas[1].x.saturating_add(2),
                areas[1].y,
                areas[1].width.saturating_sub(2),
                areas[1].height,
            ),
        );
    }
    draw_footer(frame, areas[2], app);
}

fn draw_footer(frame: &mut ratatui::Frame<'_>, area: Rect, app: &App) {
    frame.render_widget(Clear, area);
    let dim = Style::default().fg(Color::DarkGray);
    let key = Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut hint = |key_name: &str, label: &str| {
        if !spans.is_empty() {
            spans.push(Span::styled("  ", dim));
        }
        spans.push(Span::styled(key_name.to_owned(), key));
        spans.push(Span::styled(format!(" {label}"), dim));
    };

    if !app.approvals.is_empty() {
        hint("y", "allow");
        hint("n", "deny");
        if app.active_run.is_some() {
            hint("esc", "cancel");
        }
    } else {
        if app.active_run.is_none() {
            hint("enter", "send");
            hint("shift+enter", "newline");
        } else {
            hint("esc", "interrupt");
        }
    }
    hint("ctrl+c", "quit");

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_transcript(frame: &mut ratatui::Frame<'_>, area: Rect, app: &App) {
    let mut lines = Vec::new();
    for entry in &app.transcript {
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
        for (index, text) in text.lines().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                if let Some((marker, style)) = marker {
                    spans.push(Span::styled(marker, style));
                }
            } else if marker.is_some() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::raw(text.to_owned()));
            lines.push(Line::from(spans));
        }
        lines.push(Line::default());
    }
    if let Some(status) = &app.status {
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::DarkGray),
        )));
    }

    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let total_lines = paragraph.line_count(area.width);
    let max_scroll = total_lines.saturating_sub(area.height as usize);
    let scroll = max_scroll
        .saturating_sub(app.history_scroll as usize)
        .min(u16::MAX as usize) as u16;
    frame.render_widget(paragraph.scroll((scroll, 0)), area);
}
