use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Paragraph, Wrap},
};

use crate::app::App;

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());

    frame.render_widget(
        Paragraph::new("Threads").style(Style::default().add_modifier(Modifier::BOLD)),
        areas[0],
    );

    let mut lines = Vec::new();
    for (index, thread) in app.threads.items.iter().enumerate() {
        let selected = index == app.threads.selected;
        let marker_style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let title = thread
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| (!thread.preview.trim().is_empty()).then_some(thread.preview.as_str()))
            .unwrap_or("New thread");
        let title_style = if selected {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(if selected { "› " } else { "  " }, marker_style),
            Span::styled(title.to_owned(), title_style),
        ]));
    }
    if app.threads.items.is_empty() {
        let message = app.threads.status.as_deref().unwrap_or("No threads");
        lines.push(Line::from(Span::styled(
            message.to_owned(),
            Style::default().fg(Color::DarkGray),
        )));
    } else if let Some(status) = &app.threads.status {
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::DarkGray),
        )));
    }

    let offset = app
        .threads
        .selected
        .saturating_add(1)
        .saturating_sub(areas[1].height as usize);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .scroll((offset.min(u16::MAX as usize) as u16, 0))
            .wrap(Wrap { trim: false }),
        areas[1],
    );
    super::footer::draw_hints(
        frame,
        areas[2],
        &[
            ("↑/↓", "select"),
            ("enter", "open"),
            ("n", "new thread"),
            ("ctrl+c", "quit"),
        ],
    );
}
