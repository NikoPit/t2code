use std::{path::Path, sync::LazyLock};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use ratatui_textarea::TextArea;
use syntect::{
    easy::HighlightLines,
    highlighting::{FontStyle, ThemeSet},
    parsing::SyntaxSet,
};

use crate::app::conversation::{Conversation, TranscriptContent};
use crate::harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, FileChangeKind, Harness,
    HarnessThread,
};

use super::wrapping::{ellipsis_line, truncate_with_ellipsis, wrap_styled_line, wrap_with_indent};
use super::{Screen, Tui};

pub(super) struct ConversationView {
    pub(super) input: TextArea<'static>,
    pub(super) history_scroll: u16,
    pub(super) full_activity_details: bool,
}

impl Default for ConversationView {
    fn default() -> Self {
        Self {
            input: prompt_editor(),
            history_scroll: 0,
            full_activity_details: false,
        }
    }
}

impl ConversationView {
    pub(super) fn clear_prompt(&mut self) {
        self.input = prompt_editor();
        self.history_scroll = 0;
    }

    pub(super) fn toggle_activity_details(&mut self) {
        self.full_activity_details = !self.full_activity_details;
    }

    pub(super) fn scroll_history_lines(&mut self, lines: i16) {
        if lines > 0 {
            self.history_scroll = self.history_scroll.saturating_add(lines as u16);
        } else {
            self.history_scroll = self.history_scroll.saturating_sub(lines.unsigned_abs());
        }
    }

    pub(super) fn draw(
        &self,
        frame: &mut ratatui::Frame<'_>,
        conversation: &Conversation,
        working_dir: &Path,
    ) {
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
            let input_height = self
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

        self.draw_transcript(frame, areas[0], conversation);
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
                &self.input,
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
            .unwrap_or(working_dir);
        draw_footer(
            frame,
            areas[3],
            working_dir,
            conversation.current_thread.as_ref(),
        );
    }

    fn draw_transcript(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        conversation: &Conversation,
    ) {
        let mut lines = Vec::new();
        for entry in &conversation.transcript {
            let (text, marker, text_style) = match &entry.content {
                TranscriptContent::User { text } => (
                    text.as_str(),
                    Some((
                        "▎ ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                TranscriptContent::Assistant { text } => {
                    lines.extend(super::markdown::render(
                        text,
                        area.width,
                        Style::default().fg(Color::DarkGray),
                    ));
                    lines.push(Line::default());
                    continue;
                }
                TranscriptContent::System { text } => (text.as_str(), None, Style::default()),
                TranscriptContent::Activity(activity) => {
                    lines.extend(render_activity(
                        activity,
                        area.width,
                        self.full_activity_details,
                    ));
                    lines.push(Line::default());
                    continue;
                }
            };

            let text = strip_ansi_escapes::strip_str(text);
            let indent = marker.map_or("", |(marker, _)| marker);
            for text_line in text.lines() {
                for wrapped_line in wrap_with_indent(text_line, area.width, indent, indent) {
                    let content = wrapped_line.strip_prefix(indent).unwrap_or(&wrapped_line);
                    let mut spans = Vec::new();
                    if let Some((marker, style)) = marker {
                        spans.push(Span::styled(marker, style));
                    }
                    spans.push(Span::styled(content.to_owned(), text_style));
                    lines.push(Line::from(spans));
                }
            }
            lines.push(Line::default());
        }
        let paragraph = Paragraph::new(Text::from(lines));
        let total_lines = paragraph.line_count(area.width);
        let max_scroll = total_lines.saturating_sub(area.height as usize);
        let scroll = max_scroll
            .saturating_sub(self.history_scroll as usize)
            .min(u16::MAX as usize) as u16;
        frame.render_widget(paragraph.scroll((scroll, 0)), area);
    }
}

impl Tui {
    pub(super) fn open_conversation(&mut self) {
        self.conversation = ConversationView::default();
        self.screen = Screen::Conversation;
    }

    pub(super) async fn handle_conversation_event(&mut self, event: Event, harness: &impl Harness) {
        match event {
            Event::Key(key) => self.handle_conversation_key(key, harness).await,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.conversation.scroll_history_lines(3),
                MouseEventKind::ScrollDown => self.conversation.scroll_history_lines(-3),
                _ => {}
            },
            Event::Paste(text) if self.app.conversation.approvals.is_empty() => {
                self.conversation.input.insert_str(text);
            }
            _ => {}
        }
    }

    async fn handle_conversation_key(&mut self, key: KeyEvent, harness: &impl Harness) {
        if key.code == KeyCode::Esc {
            if !self.app.cancel_run() {
                self.show_threads(harness).await;
            }
            return;
        }

        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.conversation.toggle_activity_details();
            return;
        }

        if !self.app.conversation.approvals.is_empty() {
            self.handle_approval_key(key).await;
            return;
        }

        if key.code == KeyCode::Left
            && key.modifiers.is_empty()
            && self
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty())
        {
            self.show_threads(harness).await;
            return;
        }

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.input.insert_newline();
            } else {
                self.submit_prompt(harness).await;
            }
            return;
        }

        if !self.handle_history_scroll_key(key.code) {
            self.conversation.input.input(key);
        }
    }

    fn handle_history_scroll_key(&mut self, key: KeyCode) -> bool {
        let lines = match key {
            KeyCode::PageUp => 5,
            KeyCode::PageDown => -5,
            _ => return false,
        };
        self.conversation.scroll_history_lines(lines);
        true
    }

    async fn handle_approval_key(&mut self, key: KeyEvent) {
        if self.handle_history_scroll_key(key.code) {
            return;
        }
        let decision = match key.code {
            KeyCode::Char('y' | 'Y') => Some(ApprovalDecision::Allow),
            KeyCode::Char('n' | 'N') => Some(ApprovalDecision::Deny),
            _ => None,
        };
        if let (Some(decision), Some(approval)) =
            (decision, self.app.conversation.approvals.front())
        {
            let id = approval.id.clone();
            self.app.respond_to_approval(id, decision).await;
        }
    }

    async fn submit_prompt(&mut self, harness: &impl Harness) {
        let prompt = self.conversation.input.lines().join("\n");
        if self.app.submit_prompt(prompt, harness).await {
            self.conversation.clear_prompt();
        }
    }
}

fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_cursor_line_style(Style::default());
    input.set_block(ratatui::widgets::Block::default());
    input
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

fn render_activity(activity: &AgentActivity, width: u16, show_full: bool) -> Vec<Line<'static>> {
    let marker_style = Style::default().fg(Color::DarkGray);
    let action = activity_action(activity);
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
            (action.to_owned(), command.clone(), output)
        }
        AgentActivityKind::FileChange { changes } => {
            let mut heading = activity_input_line(&format!("{action} files"), action);
            heading.spans.insert(0, Span::styled("• ", marker_style));
            let mut lines = vec![heading];
            for change in changes {
                let (prefix, description) = match &change.kind {
                    FileChangeKind::Added => ("Added", change.path.clone()),
                    FileChangeKind::Modified => ("Edited", change.path.clone()),
                    FileChangeKind::Deleted => ("Deleted", change.path.clone()),
                    FileChangeKind::Renamed { to } => {
                        ("Renamed", format!("{} to {to}", change.path))
                    }
                };
                lines.push(activity_input_line(
                    &truncate_with_ellipsis(&format!("  {prefix} {description}"), width),
                    &format!("  {prefix}"),
                ));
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
            format!("{action} {name}"),
            format_activity_input(input, show_full),
            output.clone().unwrap_or_default(),
        ),
        AgentActivityKind::McpCall {
            server,
            tool,
            input,
            output,
        } => (
            format!("{action} MCP {server}.{tool}"),
            format_activity_input(input, show_full),
            output.clone().unwrap_or_default(),
        ),
    };
    let heading = if input.is_empty() {
        label.clone()
    } else {
        format!("{label} {input}")
    };
    let mut lines = if matches!(activity.kind, AgentActivityKind::CommandExecution { .. }) {
        render_command_input(&input, &label, width, show_full, marker_style)
    } else if show_full {
        render_full_input(&heading, action, width, marker_style)
    } else {
        render_compact_input(&heading, action, width, marker_style)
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

fn activity_action(activity: &AgentActivity) -> &'static str {
    match &activity.kind {
        AgentActivityKind::CommandExecution { .. } => match activity.status {
            None => "Run",
            Some(ActivityStatus::Running) => "Running",
            Some(ActivityStatus::Completed) => "Ran",
            Some(ActivityStatus::Failed) => "Failed to run",
            Some(ActivityStatus::Denied) => "Denied request to run",
        },
        AgentActivityKind::FileChange { .. } => match activity.status {
            None => "Edit",
            Some(ActivityStatus::Running) => "Editing",
            Some(ActivityStatus::Completed) => "Edited",
            Some(ActivityStatus::Failed) => "Failed to edit",
            Some(ActivityStatus::Denied) => "Denied request to edit",
        },
        AgentActivityKind::ToolCall { .. } | AgentActivityKind::McpCall { .. } => {
            match activity.status {
                None => "Call",
                Some(ActivityStatus::Running) => "Calling",
                Some(ActivityStatus::Completed) => "Called",
                Some(ActivityStatus::Failed) => "Failed to call",
                Some(ActivityStatus::Denied) => "Denied request to call",
            }
        }
    }
}

fn format_activity_input(input: &serde_json::Value, show_full: bool) -> String {
    if show_full {
        serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string())
    } else {
        input.to_string()
    }
}

fn activity_input_line(input: &str, prefix: &str) -> Line<'static> {
    let Some(content) = input.strip_prefix(prefix) else {
        return Line::raw(input.to_owned());
    };
    Line::from(vec![
        Span::styled(
            prefix.to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(content.to_owned()),
    ])
}

fn render_compact_input(
    input: &str,
    prefix: &str,
    width: u16,
    marker_style: Style,
) -> Vec<Line<'static>> {
    render_compact_styled_input(
        &activity_input_line(input, prefix),
        width,
        marker_style,
        false,
    )
}

fn render_compact_styled_input(
    input: &Line<'_>,
    width: u16,
    marker_style: Style,
    has_more_lines: bool,
) -> Vec<Line<'static>> {
    let available_width = width.saturating_sub(2);
    let text = input.to_string();
    let truncated = has_more_lines || input.width() > usize::from(available_width);
    let visible = if has_more_lines {
        ellipsis_line(&text, available_width)
    } else {
        truncate_with_ellipsis(&text, available_width)
    };
    let ellipsis_length = if truncated {
        usize::from(available_width.min(3))
    } else {
        0
    };
    let content_length = visible.len() - ellipsis_length;
    let mut remaining = content_length;
    let mut spans = vec![Span::styled("• ", marker_style)];
    for span in &input.spans {
        let length = remaining.min(span.content.len());
        if length > 0 {
            spans.push(Span::styled(
                span.content[..length].to_owned(),
                input.style.patch(span.style),
            ));
            remaining -= length;
        }
        if remaining == 0 {
            break;
        }
    }
    if truncated {
        spans.push(Span::raw(visible[content_length..].to_owned()));
    }
    vec![Line::from(spans)]
}

fn render_command_input(
    command: &str,
    prefix: &str,
    width: u16,
    show_full: bool,
    marker_style: Style,
) -> Vec<Line<'static>> {
    let mut source_lines = highlight_shell(command);
    if source_lines.is_empty() {
        source_lines.push(Line::default());
    }
    let separator = if command.is_empty() { "" } else { " " };
    source_lines[0].spans.insert(
        0,
        Span::styled(
            format!("{prefix}{separator}"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    );

    if !show_full {
        return render_compact_styled_input(
            &source_lines[0],
            width,
            marker_style,
            source_lines.len() > 1,
        );
    }
    source_lines
        .iter()
        .enumerate()
        .flat_map(|(index, line)| wrap_styled_line(line, width, index == 0, marker_style))
        .collect()
}

fn highlight_shell(command: &str) -> Vec<Line<'static>> {
    static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
    static THEMES: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

    let syntax = SYNTAXES
        .find_syntax_by_token("sh")
        .unwrap_or_else(|| SYNTAXES.find_syntax_plain_text());
    let mut highlighter = HighlightLines::new(syntax, &THEMES.themes["base16-ocean.dark"]);
    command
        .split_inclusive('\n')
        .map(|line| match highlighter.highlight_line(line, &SYNTAXES) {
            Ok(tokens) => Line::from(
                tokens
                    .into_iter()
                    .map(|(syntax_style, text)| {
                        let color = syntax_style.foreground;
                        let mut style = Style::default().fg(Color::Rgb(color.r, color.g, color.b));
                        for (font_style, modifier) in [
                            (FontStyle::BOLD, Modifier::BOLD),
                            (FontStyle::ITALIC, Modifier::ITALIC),
                            (FontStyle::UNDERLINE, Modifier::UNDERLINED),
                        ] {
                            if syntax_style.font_style.contains(font_style) {
                                style = style.add_modifier(modifier);
                            }
                        }
                        Span::styled(text.trim_end_matches(['\r', '\n']).to_owned(), style)
                    })
                    .collect::<Vec<_>>(),
            ),
            Err(_) => Line::raw(line.trim_end_matches(['\r', '\n']).to_owned()),
        })
        .collect()
}

fn render_full_input(
    input: &str,
    prefix: &str,
    width: u16,
    marker_style: Style,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, input_line) in input.lines().enumerate() {
        let source = if index == 0 {
            activity_input_line(input_line, prefix)
        } else {
            Line::raw(input_line.to_owned())
        };
        lines.extend(wrap_styled_line(&source, width, index == 0, marker_style));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_activity(command: &str) -> AgentActivity {
        AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::CommandExecution {
                command: command.to_owned(),
                output: None,
                exit_code: Some(0),
            },
        }
    }

    #[test]
    fn commands_have_shell_syntax_colors_and_a_bold_action() {
        let command = "printf '%s' \"$HOME\" | cat";
        let lines = render_activity(&command_activity(command), 80, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), format!("• Ran {command}"));
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::DarkGray));
        assert_eq!(lines[0].spans[1].content, "Ran ");
        assert_eq!(
            lines[0].spans[1].style,
            Style::default().add_modifier(Modifier::BOLD)
        );

        let colors = lines[0].spans[2..]
            .iter()
            .filter_map(|span| span.style.fg)
            .collect::<std::collections::HashSet<_>>();
        assert!(colors.len() > 1);
        assert!(lines[0].spans.iter().all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn commands_and_markdown_code_use_the_default_theme() {
        let command = "printf 'hello'";
        let activity = render_activity(&command_activity(command), 80, false);
        let markdown =
            crate::tui::markdown::render(&format!("```sh\n{command}\n```"), 80, Style::default());
        for lines in [activity, markdown] {
            let string = lines
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("hello"))
                .unwrap();
            assert_eq!(string.style.fg, Some(Color::Rgb(163, 190, 140)));
            assert!(
                lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .all(|span| { matches!(span.style.bg, None | Some(Color::Reset)) })
            );
        }
    }

    #[test]
    fn compact_command_highlighting_survives_truncation() {
        let command = "printf 'hello' && echo a-very-long-argument-that-does-not-fit";
        let lines = render_activity(&command_activity(command), 40, false);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].to_string().ends_with("..."));
        assert!(lines[0].width() <= 40);
        assert!(lines[0].spans.iter().any(|span| {
            span.content.contains("hello") && matches!(span.style.fg, Some(Color::Rgb(..)))
        }));
        assert_eq!(lines[0].spans.last().unwrap().content, "...");
        assert_eq!(lines[0].spans.last().unwrap().style, Style::default());
    }

    #[test]
    fn full_commands_keep_colors_across_wrapped_lines() {
        let command = "printf 'first second third fourth fifth sixth seventh'";
        let lines = render_activity(&command_activity(command), 30, true);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width() <= 30));
        assert!(lines[1..].iter().all(|line| line.spans[0].content == "  "));
        assert!(lines[1..].iter().all(|line| {
            line.spans[1..]
                .iter()
                .all(|span| matches!(span.style.fg, Some(Color::Rgb(..))))
        }));
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>().join(" "),
            format!("• Ran {command}")
        );
    }

    #[test]
    fn multiline_commands_expand_without_losing_their_text() {
        let command = "printf '%s' \"first\nsecond\"\necho done";
        let activity = command_activity(command);
        let compact = render_activity(&activity, 80, false);
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0].to_string(), "• Ran printf '%s' \"first...");

        let full = render_activity(&activity, 80, true);
        assert_eq!(
            full.iter().map(Line::to_string).collect::<Vec<_>>(),
            ["• Ran printf '%s' \"first", "  second\"", "  echo done"]
        );
        let quoted = full[0]
            .spans
            .iter()
            .find(|span| span.content.contains("first"))
            .unwrap();
        assert_eq!(full[1].spans[1].style, quoted.style);
    }

    #[test]
    fn command_truncation_handles_unicode_and_narrow_terminals() {
        let activity = command_activity("echo '你好🙂 world'");
        for width in 0..45 {
            let lines = render_activity(&activity, width, false);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].width() <= usize::from(width.max(2)));
        }
    }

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
