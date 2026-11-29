use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use t2code_app::threads::{StatusKind, ThreadStatus};
use t2code_harness::AgentStatus;

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, area: Rect, status: &ThreadStatus) {
    let color = match status.kind {
        StatusKind::Info => Color::DarkGray,
        StatusKind::Error => Color::Red,
    };
    frame.render_widget(
        Paragraph::new(status.text.as_str()).style(Style::default().fg(color)),
        area,
    );
}

pub(crate) fn draw_run(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    status: &AgentStatus,
    spinner_frame: usize,
) {
    let text_color = if status.is_error() {
        Color::Red
    } else {
        Color::DarkGray
    };
    if status.show_spinner() {
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let spinner = SPINNER[spinner_frame % SPINNER.len()];
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(spinner, Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!(" {}", status.text()),
                    Style::default().fg(text_color),
                ),
            ])),
            area,
        );
    } else {
        frame.render_widget(
            Paragraph::new(status.text()).style(Style::default().fg(text_color)),
            area,
        );
    }
}
