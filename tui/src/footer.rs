use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

pub(super) fn draw(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    values: impl IntoIterator<Item = String>,
) {
    let mut spans = vec![Span::raw(" ")];
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        }
        spans.push(Span::styled(value, Style::default().fg(Color::White)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
