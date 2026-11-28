use std::path::Path;

use ratatui::{
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, conversation::TranscriptContent};
use crate::harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChangeKind, HarnessThread,
};

use super::wrapping::wrap_with_indent;

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let conversation = &app.conversation;
    let has_approval = !conversation.approvals.is_empty();
    let status_height = u16::from(conversation.status.is_some());
    let footer_height = 1;
    let max_composer_height = frame
        .area()
        .height
        .saturating_sub(status_height + footer_height + 1);
    let composer_height = if has_approval {
        6.min(max_composer_height)
    } else {
        let input_height = conversation
            .input
            .lines()
            .len()
            .max(1)
            .min(usize::from(u16::MAX - 2)) as u16;
        input_height.saturating_add(2).min(max_composer_height)
    };
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(status_height),
            Constraint::Length(composer_height),
            Constraint::Length(footer_height),
        ])
        .split(frame.area());

    draw_transcript(frame, areas[0], app);
    if let Some(status) = &conversation.status {
        super::status::draw(frame, areas[1], status);
    }
    if let Some(approval) = conversation.approvals.front() {
        frame.render_widget(
            Paragraph::new(format!("Allow once? y / n\n{}", approval.description))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Yellow)),
                ),
            areas[2],
        );
    } else {
        let input_area = areas[2].inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        frame.render_widget(
            Paragraph::new("›").style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(
                input_area.x,
                input_area.y,
                2.min(input_area.width),
                input_area.height,
            ),
        );
        frame.render_widget(
            &conversation.input,
            Rect::new(
                input_area.x.saturating_add(2),
                input_area.y,
                input_area.width.saturating_sub(2),
                input_area.height,
            ),
        );
    }
    let working_dir = conversation
        .current_thread
        .as_ref()
        .and_then(|thread| thread.working_dir.as_deref())
        .unwrap_or(&app.working_dir);
    draw_footer(
        frame,
        areas[3],
        working_dir,
        conversation.current_thread.as_ref(),
    );
}

fn draw_footer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    working_dir: &Path,
    thread: Option<&HarnessThread>,
) {
    let separator = Style::default().fg(Color::DarkGray);
    let value = Style::default().fg(Color::White);
    let thread_name = thread
        .and_then(|thread| thread.name.as_deref())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            thread.and_then(|thread| {
                (!thread.preview.trim().is_empty()).then_some(thread.preview.as_str())
            })
        })
        .unwrap_or("New thread");

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(working_dir.display().to_string(), value),
            Span::styled(" · ", separator),
            Span::styled(thread_name.to_owned(), value),
        ])),
        area,
    );
}

fn draw_transcript(frame: &mut ratatui::Frame<'_>, area: Rect, app: &App) {
    let mut lines = Vec::new();
    for entry in &app.conversation.transcript {
        let (text, marker) = match &entry.content {
            TranscriptContent::User { text } => (
                text.as_str(),
                Some((
                    "› ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
            ),
            TranscriptContent::Assistant { text } => {
                lines.extend(super::markdown::render(
                    text,
                    area.width,
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));
                lines.push(Line::default());
                continue;
            }
            TranscriptContent::System { text } => (text.as_str(), None),
            TranscriptContent::Activity(activity) => {
                lines.extend(render_activity(
                    activity,
                    area.width,
                    app.conversation.full_activity_details,
                ));
                lines.push(Line::default());
                continue;
            }
        };

        let text = strip_ansi_escapes::strip_str(text);
        let continuation_indent = if marker.is_some() { "  " } else { "" };
        let mut first_line = true;
        for text_line in text.lines() {
            let initial_indent = if first_line {
                marker.map_or("", |(marker, _)| marker)
            } else {
                continuation_indent
            };
            for (wrapped_index, wrapped_line) in
                wrap_with_indent(text_line, area.width, initial_indent, continuation_indent)
                    .into_iter()
                    .enumerate()
            {
                let indent = if wrapped_index == 0 {
                    initial_indent
                } else {
                    continuation_indent
                };
                let content = wrapped_line.strip_prefix(indent).unwrap_or(&wrapped_line);
                let mut spans = Vec::new();
                if first_line && wrapped_index == 0 {
                    if let Some((marker, style)) = marker {
                        spans.push(Span::styled(marker, style));
                    }
                } else if !indent.is_empty() {
                    spans.push(Span::raw(indent));
                }
                spans.push(Span::raw(content.to_owned()));
                lines.push(Line::from(spans));
                first_line = false;
            }
        }
        lines.push(Line::default());
    }
    let paragraph = Paragraph::new(Text::from(lines));
    let total_lines = paragraph.line_count(area.width);
    let max_scroll = total_lines.saturating_sub(area.height as usize);
    let scroll = max_scroll
        .saturating_sub(app.conversation.history_scroll as usize)
        .min(u16::MAX as usize) as u16;
    frame.render_widget(paragraph.scroll((scroll, 0)), area);
}

fn render_activity(activity: &AgentActivity, width: u16, show_full: bool) -> Vec<Line<'static>> {
    let marker_style = Style::default().fg(Color::Yellow);
    let status = activity
        .status
        .map(activity_status_label)
        .unwrap_or_default();
    let (label, input, output) = match &activity.kind {
        AgentActivityKind::CommandExecution {
            command,
            output,
            exit_code,
        } => {
            let mut output = output.clone().unwrap_or_default();
            if let Some(exit_code) = exit_code.filter(|code| *code != 0) {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&format!("Exit code: {exit_code}"));
            }
            ("shell".to_owned(), command.clone(), output)
        }
        AgentActivityKind::FileChange { changes } => {
            let mut lines = vec![Line::from(vec![
                Span::styled("• ", marker_style),
                Span::raw(format!("{status}File changes")),
            ])];
            for change in changes {
                let description = match &change.kind {
                    FileChangeKind::Added => format!("Added {}", change.path),
                    FileChangeKind::Modified => format!("Edited {}", change.path),
                    FileChangeKind::Deleted => format!("Deleted {}", change.path),
                    FileChangeKind::Renamed { to } => {
                        format!("Renamed {} to {to}", change.path)
                    }
                };
                lines.push(Line::from(Span::raw(truncate_with_ellipsis(
                    &format!("  {description}"),
                    width,
                ))));
                if show_full && !change.diff.is_empty() {
                    lines.extend(
                        change
                            .diff
                            .lines()
                            .flat_map(|line| wrap_with_indent(line, width, "  ", "  "))
                            .map(|line| Line::from(Span::raw(line))),
                    );
                }
            }
            return lines;
        }
        AgentActivityKind::ToolCall {
            name,
            input,
            output,
        } => (
            name.clone(),
            format_activity_input(input, show_full),
            output.clone().unwrap_or_default(),
        ),
        AgentActivityKind::McpCall {
            server,
            tool,
            input,
            output,
        } => (
            format!("MCP {server}.{tool}"),
            format_activity_input(input, show_full),
            output.clone().unwrap_or_default(),
        ),
    };
    let heading = if input.is_empty() {
        format!("{status}{label}")
    } else {
        format!("{status}{label} {input}")
    };
    let mut lines = if show_full {
        render_full_input(&heading, width, marker_style)
    } else {
        render_compact_input(&heading, width, marker_style)
    };

    if !output.is_empty() {
        let output_style = if show_full {
            Style::default()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let mut output_lines = Vec::new();
        for line in output.lines() {
            if show_full {
                output_lines.extend(wrap_with_indent(line, width, "  ", "  "));
            } else {
                output_lines.push(truncate_with_ellipsis(line, width.saturating_sub(2)));
            }
        }
        let hidden_line_count = if show_full {
            0
        } else {
            output_lines.len().saturating_sub(3)
        };
        if hidden_line_count > 0 {
            output_lines.truncate(3);
        }
        lines.extend(output_lines.into_iter().map(|line| {
            Line::from(vec![
                Span::styled("  ", output_style),
                Span::styled(line, output_style),
            ])
        }));
        if hidden_line_count > 0 {
            let line_label = if hidden_line_count == 1 {
                "line"
            } else {
                "lines"
            };
            lines.push(Line::from(vec![
                Span::styled("  ", output_style),
                Span::styled(
                    format!("+ {hidden_line_count} {line_label} (ctrl+t to expand)"),
                    output_style,
                ),
            ]));
        }
    }

    lines
}

fn activity_status_label(status: ActivityStatus) -> String {
    match status {
        ActivityStatus::Running => "Running: ",
        ActivityStatus::Completed => "Finished: ",
        ActivityStatus::Failed => "Failed: ",
        ActivityStatus::Denied => "Denied: ",
    }
    .to_owned()
}

fn format_activity_input(input: &serde_json::Value, show_full: bool) -> String {
    if show_full {
        serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string())
    } else {
        input.to_string()
    }
}

fn render_compact_input(input: &str, width: u16, marker_style: Style) -> Vec<Line<'static>> {
    let marker = "• ";
    let available_width = width.saturating_sub(2);
    let input = truncate_with_ellipsis(input, available_width);
    vec![Line::from(vec![
        Span::styled(marker, marker_style),
        Span::raw(input),
    ])]
}

fn render_full_input(input: &str, width: u16, marker_style: Style) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut first_line = true;
    for input_line in input.lines() {
        let initial_indent = if first_line { "• " } else { "  " };
        for (index, line) in wrap_with_indent(input_line, width, initial_indent, "  ")
            .into_iter()
            .enumerate()
        {
            let indent = if index == 0 { initial_indent } else { "  " };
            let content = line.strip_prefix(indent).unwrap_or(&line).to_owned();
            let mut spans = Vec::new();
            if first_line && index == 0 {
                spans.push(Span::styled("• ", marker_style));
            } else {
                spans.push(Span::raw(indent.to_owned()));
            }
            spans.push(Span::raw(content));
            lines.push(Line::from(spans));
            first_line = false;
        }
    }
    lines
}

fn truncate_with_ellipsis(text: &str, width: u16) -> String {
    if UnicodeWidthStr::width(text) <= usize::from(width) {
        return text.to_owned();
    }
    ellipsis_line(text, width)
}

fn ellipsis_line(text: &str, width: u16) -> String {
    let width = usize::from(width);
    if width <= 3 {
        return ".".repeat(width);
    }
    let max_prefix_width = width - 3;
    let mut prefix = String::new();
    let mut prefix_width = 0;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if prefix_width + character_width > max_prefix_width {
            break;
        }
        prefix.push(character);
        prefix_width += character_width;
    }
    prefix.push_str("...");
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_uses_a_grey_dot_between_white_values() {
        use ratatui::{Terminal, backend::TestBackend};

        let working_dir = Path::new("workspace").join("t2code");
        let thread = HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("New thread".to_owned()),
            preview: String::new(),
            working_dir: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| draw_footer(frame, frame.area(), &working_dir, Some(&thread)))
            .unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.starts_with(" workspace/t2code · New thread"));

        let path_width = working_dir.display().to_string().len() as u16;
        assert_eq!(terminal.backend().buffer()[(1, 0)].fg, Color::White);
        assert_eq!(
            terminal.backend().buffer()[(path_width + 2, 0)].symbol(),
            "·"
        );
        assert_eq!(
            terminal.backend().buffer()[(path_width + 2, 0)].fg,
            Color::DarkGray
        );
        assert_eq!(
            terminal.backend().buffer()[(path_width + 4, 0)].fg,
            Color::White
        );
    }
}
