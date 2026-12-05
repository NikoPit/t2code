use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use t2code_app::threads::{StatusKind, ThreadStatus};
use t2code_harness::AgentStatus;

pub(crate) fn draw_thread(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    status: &ThreadStatus,
    spinner_frame: usize,
) {
    draw_status(
        frame,
        area,
        &status.text,
        status.kind == StatusKind::Error,
        status.show_spinner(),
        spinner_frame,
    );
}

pub(crate) fn draw_run(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    status: &AgentStatus,
    spinner_frame: usize,
) {
    draw_status(
        frame,
        area,
        status.text(),
        status.is_error(),
        status.show_spinner(),
        spinner_frame,
    );
}

pub(crate) fn draw_error(frame: &mut ratatui::Frame<'_>, area: Rect, text: &str) {
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(Color::Red)),
        area,
    );
}

fn draw_status(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    text: &str,
    is_error: bool,
    show_spinner: bool,
    spinner_frame: usize,
) {
    let text_color = if is_error {
        Color::Red
    } else {
        Color::DarkGray
    };
    if show_spinner {
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let spinner = SPINNER[spinner_frame % SPINNER.len()];
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(spinner, Style::default().fg(Color::Cyan)),
                Span::styled(format!(" {text}"), Style::default().fg(text_color)),
            ])),
            area,
        );
    } else {
        frame.render_widget(
            Paragraph::new(text).style(Style::default().fg(text_color)),
            area,
        );
    }
}

pub(crate) fn draw_quit_confirmation(frame: &mut ratatui::Frame<'_>, area: Rect) {
    frame.render_widget(
        Paragraph::new("Press Ctrl+C again to quit").style(Style::default().fg(Color::Yellow)),
        area,
    );
}
