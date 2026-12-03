use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::wrapping::{ACTIVITY_INDENT, ellipsis_line, wrap_with_indent};

pub(super) struct ApprovalPrompt {
    lines: Vec<Line<'static>>,
}

impl ApprovalPrompt {
    pub(super) fn new(description: &str, width: u16) -> Self {
        let mut lines = vec![Line::default()];
        lines.extend(
            wrap_with_indent(
                "Allow this action?",
                width,
                ACTIVITY_INDENT,
                ACTIVITY_INDENT,
            )
            .into_iter()
            .map(|line| Line::styled(line, Style::default().add_modifier(Modifier::BOLD))),
        );
        lines.push(Line::default());
        let description = strip_ansi_escapes::strip_str(description);
        for line in description.lines() {
            lines.extend(
                wrap_with_indent(line, width, ACTIVITY_INDENT, ACTIVITY_INDENT)
                    .into_iter()
                    .map(Line::raw),
            );
        }
        lines.push(Line::default());
        Self { lines }
    }

    pub(super) fn height(&self) -> u16 {
        self.lines
            .len()
            .saturating_add(2)
            .min(usize::from(u16::MAX)) as u16
    }

    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        if area.is_empty() {
            return;
        }
        let actions_y = area.bottom().saturating_sub(2).max(area.y);
        let body_area = Rect::new(area.x, area.y, area.width, actions_y - area.y);
        let mut lines = self.lines.clone();
        let body_height = usize::from(body_area.height);
        if lines.len() > body_height && body_height > 0 {
            lines.truncate(body_height);
            let last_line = lines.last_mut().expect("body has at least one row");
            *last_line = Line::raw(ellipsis_line(&last_line.to_string(), area.width));
        }
        frame.render_widget(Paragraph::new(lines), body_area);

        let allow_style = Style::default().fg(Color::Gray);
        let deny_style = Style::default().fg(Color::Red);
        let actions = Line::from(vec![
            Span::raw(ACTIVITY_INDENT),
            Span::styled("allow ", allow_style),
            Span::styled("y", allow_style.add_modifier(Modifier::BOLD)),
            Span::styled(" · ", Style::default().fg(Color::DarkGray)),
            Span::styled("deny ", deny_style),
            Span::styled("n", deny_style.add_modifier(Modifier::BOLD)),
        ]);
        frame.render_widget(
            Paragraph::new(actions),
            Rect::new(area.x, actions_y, area.width, 1),
        );
    }
}
