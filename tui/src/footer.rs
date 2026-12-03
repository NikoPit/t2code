use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

pub(super) fn draw<'a>(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    values: impl IntoIterator<Item = impl Into<Line<'a>>>,
) {
    let mut spans = vec![Span::raw(" ")];
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        }
        spans.extend(value.into().spans);
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().fg(Color::White)),
        area,
    );
}
