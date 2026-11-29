use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::Paragraph,
};

use t2code_app::status::{StatusKind, StatusMessage};

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, area: Rect, status: &StatusMessage) {
    let color = match status.kind {
        StatusKind::Info => Color::DarkGray,
        StatusKind::Error => Color::Red,
    };
    frame.render_widget(
        Paragraph::new(status.text.as_str()).style(Style::default().fg(color)),
        area,
    );
}
