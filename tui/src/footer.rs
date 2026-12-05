use ratatui::{
    layout::{Alignment, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

pub(super) fn draw<'a>(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    values: impl IntoIterator<Item = impl Into<Line<'a>>>,
) {
    frame.render_widget(
        Paragraph::new(join_values(values)).style(Style::default().fg(Color::White)),
        area,
    );
}

pub(super) fn draw_split<'a>(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    left: impl IntoIterator<Item = impl Into<Line<'a>>>,
    right: impl IntoIterator<Item = impl Into<Line<'a>>>,
) {
    let left = join_values(left);
    let right = join_values(right);
    let horizontal_padding = 2.min(area.width / 2);
    let content_area = Rect::new(
        area.x.saturating_add(horizontal_padding),
        area.y,
        area.width
            .saturating_sub(horizontal_padding.saturating_mul(2)),
        area.height,
    );
    let left_width = line_width(&left);
    let right_width = line_width(&right);

    if left_width.saturating_add(right_width).saturating_add(2) <= content_area.width {
        frame.render_widget(
            Paragraph::new(left).style(Style::default().fg(Color::White)),
            content_area,
        );
        frame.render_widget(
            Paragraph::new(right)
                .alignment(Alignment::Right)
                .style(Style::default().fg(Color::White)),
            content_area,
        );
    } else {
        let mut spans = left.spans;
        if !spans.is_empty() && !right.spans.is_empty() {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        }
        spans.extend(right.spans);
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().fg(Color::White)),
            content_area,
        );
    }
}

fn join_values<'a>(values: impl IntoIterator<Item = impl Into<Line<'a>>>) -> Line<'a> {
    let mut spans = Vec::new();
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        }
        spans.extend(value.into().spans);
    }
    Line::from(spans)
}

fn line_width(line: &Line<'_>) -> u16 {
    line.spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>()
        .min(usize::from(u16::MAX)) as u16
}
