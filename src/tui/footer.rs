use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};

pub(crate) fn draw_hints(frame: &mut ratatui::Frame<'_>, area: Rect, hints: &[(&str, &str)]) {
    frame.render_widget(Clear, area);
    let dim = Style::default().fg(Color::DarkGray);
    let key = Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    for (key_name, label) in hints {
        if !spans.is_empty() {
            spans.push(Span::styled("  ", dim));
        }
        spans.push(Span::styled((*key_name).to_owned(), key));
        spans.push(Span::styled(format!(" {label}"), dim));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
