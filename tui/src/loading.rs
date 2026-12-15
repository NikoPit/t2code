use ratatui::{
    layout::{Alignment, Constraint, Layout},
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

/// Draws the screen shown while the first thread listing is in flight.
pub(super) fn draw(frame: &mut ratatui::Frame<'_>, spinner_frame: usize) {
    let rows = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .split(frame.area());
    let line = Line::from(vec![
        Span::styled(
            super::spinner_glyph(spinner_frame),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(" Loading threads", Style::default().fg(Color::DarkGray)),
    ]);
    frame.render_widget(Paragraph::new(line).alignment(Alignment::Center), rows[1]);
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, style::Color};
    use t2code_app::threads::ThreadOperation;

    use crate::test_support::{test_harnesses, test_refresh_results};
    use crate::{Screen, Tui, draw};

    /// A Tui whose initial thread listing is in flight, as `run_event_loop` sets it up.
    fn loading_ui() -> Tui {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        ui.show_loading();
        assert_eq!(
            ui.app.threads().active_operation(),
            Some(&ThreadOperation::Loading)
        );
        ui
    }

    #[test]
    fn the_loading_screen_replaces_the_thread_menu() {
        let mut ui = loading_ui();
        assert!(ui.spinner_active());
        let mut terminal = Terminal::new(TestBackend::new(40, 5)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let row = |y: u16| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert_eq!(row(2).trim(), "⠋ Loading threads");
        assert!(row(2).starts_with(' '));
        assert!(!row(0).starts_with("Threads"));
        assert_eq!(row(4).trim(), "");
        assert!((0..5).all(|y| !row(y).contains("No threads")));
        let spinner_x = (0..40).find(|x| buffer[(*x, 2)].symbol() == "⠋").unwrap();
        assert_eq!(buffer[(spinner_x, 2)].fg, Color::Cyan);
    }

    #[test]
    fn a_settled_list_leaves_the_loading_screen() {
        let mut ui = loading_ui();
        ui.finish_thread_refresh(
            test_refresh_results(Ok(vec![t2code_harness::test_support::test_thread()])),
            false,
        );

        assert_eq!(ui.screen, Screen::Threads);
        let mut terminal = Terminal::new(TestBackend::new(40, 5)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y: u16| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert!(row(0).starts_with("Threads"));
        assert!((0..5).all(|y| !row(y).contains("Loading threads")));
    }
}
