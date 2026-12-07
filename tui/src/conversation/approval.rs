use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::wrapping::{ellipsis_line, wrap_with_indent};

pub(super) struct ApprovalPrompt {
    lines: Vec<Line<'static>>,
}

impl ApprovalPrompt {
    pub(super) fn new(description: &str, width: u16) -> Self {
        let text_width = width.saturating_sub(2);
        let mut lines = vec![Line::default()];
        lines.extend(
            wrap_with_indent("Allow this action?", text_width, "", "")
                .into_iter()
                .map(|line| Line::styled(line, Style::default().add_modifier(Modifier::BOLD))),
        );
        lines.push(Line::default());
        let description = strip_ansi_escapes::strip_str(description);
        for line in description.lines() {
            lines.extend(
                wrap_with_indent(line, text_width, "", "")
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
            *last_line = Line::raw(ellipsis_line(
                &last_line.to_string(),
                area.width.saturating_sub(2),
            ));
        }
        let marker_style = Style::default().fg(Color::Yellow);
        let action_row = actions_y.saturating_sub(area.y);
        let first_text_row = lines.iter().position(|line| !line.to_string().is_empty());
        let last_text_row = lines.iter().rposition(|line| !line.to_string().is_empty());
        let marker_lines = (0..area.height)
            .map(|row| {
                let row_index = usize::from(row);
                let is_inside_text = first_text_row
                    .zip(last_text_row)
                    .is_some_and(|(first, last)| (first..=last).contains(&row_index));
                if is_inside_text || row == action_row {
                    Line::from(Span::styled("▎ ", marker_style))
                } else {
                    Line::default()
                }
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(marker_lines),
            Rect::new(area.x, area.y, 2.min(area.width), area.height),
        );
        let text_area = Rect::new(
            body_area.x.saturating_add(2),
            body_area.y,
            body_area.width.saturating_sub(2),
            body_area.height,
        );
        frame.render_widget(Paragraph::new(lines), text_area);

        let action_style = Style::default().fg(Color::Gray);
        let actions = Line::from(vec![
            Span::styled("allow ", action_style),
            Span::styled("y", action_style.add_modifier(Modifier::BOLD)),
            Span::styled(" · ", Style::default().fg(Color::DarkGray)),
            Span::styled("deny ", action_style),
            Span::styled("n", action_style.add_modifier(Modifier::BOLD)),
        ]);
        frame.render_widget(
            Paragraph::new(actions),
            Rect::new(
                area.x.saturating_add(2),
                actions_y,
                area.width.saturating_sub(2),
                1,
            ),
        );
    }
}
