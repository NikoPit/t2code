use std::{path::Path, sync::LazyLock};

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use syntect::{
    easy::HighlightLines,
    highlighting::{FontStyle, ThemeSet},
    parsing::SyntaxSet,
};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind, PlanStep,
    PlanStepStatus,
};

use super::super::wrapping::{
    ACTIVITY_INDENT, display_path, ellipsis_line, truncate_with_ellipsis, wrap_styled_line,
    wrap_with_indent,
};

pub(super) fn render_activity(
    activity: &AgentActivity,
    width: u16,
    show_full: bool,
) -> Vec<Line<'static>> {
    let action = activity_action(activity).unwrap_or_default();
    let (label, input, output) = match &activity.kind {
        AgentActivityKind::CommandExecution {
            command,
            display_command,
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
            // The adapter owns display formatting. Other backends can use the original.
            let input = display_command.as_ref().unwrap_or(command).clone();
            (action.to_owned(), input, output)
        }
        AgentActivityKind::FileChange { changes } => {
            return render_file_changes(action, changes, width, show_full);
        }
        AgentActivityKind::Search {
            name,
            input,
            output,
        }
        | AgentActivityKind::Read {
            name,
            input,
            output,
        }
        | AgentActivityKind::Fetch {
            name,
            input,
            output,
        }
        | AgentActivityKind::ToolCall {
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
        AgentActivityKind::Thinking { text } => {
            return render_thinking(text, width, show_full);
        }
        AgentActivityKind::ContextCompaction { summary, error } => {
            let mut output = summary.clone();
            if let Some(error) = error {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(error);
            }
            (action.to_owned(), String::new(), output)
        }
        AgentActivityKind::Plan { steps } => {
            return render_plan(action, steps, width, show_full);
        }
        AgentActivityKind::Subagent { name, task, output } => {
            let label = if name.is_empty() {
                action.to_owned()
            } else {
                format!("{action} {name}")
            };
            (label, task.clone(), output.clone().unwrap_or_default())
        }
    };
    let heading = if input.is_empty() {
        label.clone()
    } else {
        format!("{label} {input}")
    };
    let mut lines = if matches!(activity.kind, AgentActivityKind::CommandExecution { .. }) {
        render_command_input(&input, &label, width, show_full)
    } else if show_full {
        render_full_input(&heading, action, width)
    } else {
        render_compact_input(&heading, action, width)
    };

    if !output.is_empty() {
        let output_style = if show_full {
            Style::default()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        push_activity_body(
            &mut lines,
            output.lines(),
            width,
            show_full,
            |_| output_style,
            output_style,
            output_style,
        );
    }

    lines
}

/// Renders a thought block as its reasoning text alone, in the dim colour that sets it
/// apart from the agent's actual output.
fn render_thinking(text: &str, width: u16, show_full: bool) -> Vec<Line<'static>> {
    let style = Style::default().fg(Color::DarkGray);
    let mut lines = Vec::new();
    push_activity_body(
        &mut lines,
        text.lines(),
        width,
        show_full,
        |_| style,
        style,
        style,
    );
    lines
}

fn render_file_changes(
    action: &str,
    changes: &[FileChange],
    width: u16,
    show_full: bool,
) -> Vec<Line<'static>> {
    match changes {
        [] => render_heading(action, action, width, show_full),
        [change] => {
            let heading = format!("{action} {}", file_change_description(change));
            let mut lines = render_heading(&heading, action, width, show_full);
            if !change.diff.is_empty() {
                let diff_lines = change
                    .diff
                    .lines()
                    .filter(|line| show_full || !line.starts_with("@@"));
                push_activity_body(
                    &mut lines,
                    diff_lines,
                    width,
                    show_full,
                    diff_line_style,
                    Style::default(),
                    Style::default().fg(Color::DarkGray),
                );
            }
            lines
        }
        _ => {
            let heading = format!("{action} {} files", changes.len());
            let mut lines = render_heading(&heading, action, width, show_full);
            if show_full {
                for change in changes {
                    let summary = format!(
                        "{} {}",
                        file_change_verb(&change.kind),
                        file_change_description(change)
                    );
                    for wrapped in
                        wrap_with_indent(&summary, width, ACTIVITY_INDENT, ACTIVITY_INDENT)
                    {
                        lines.push(Line::from(vec![
                            Span::raw(ACTIVITY_INDENT),
                            Span::styled(wrapped, Style::default().add_modifier(Modifier::BOLD)),
                        ]));
                    }
                    if !change.diff.is_empty() {
                        push_activity_body(
                            &mut lines,
                            change.diff.lines(),
                            width,
                            true,
                            diff_line_style,
                            Style::default(),
                            Style::default().fg(Color::DarkGray),
                        );
                    }
                }
            } else {
                let summaries = changes
                    .iter()
                    .map(|change| {
                        format!(
                            "{} {}",
                            file_change_verb(&change.kind),
                            file_change_description(change)
                        )
                    })
                    .collect::<Vec<_>>();
                let style = Style::default().fg(Color::DarkGray);
                push_activity_body(
                    &mut lines,
                    summaries.iter().map(String::as_str),
                    width,
                    false,
                    |_| style,
                    style,
                    style,
                );
            }
            lines
        }
    }
}

fn render_plan(
    action: &str,
    steps: &[PlanStep],
    width: u16,
    show_full: bool,
) -> Vec<Line<'static>> {
    let heading = if steps.is_empty() {
        action.to_owned()
    } else {
        let completed = steps
            .iter()
            .filter(|step| step.status == PlanStepStatus::Completed)
            .count();
        format!("{action} ({completed}/{})", steps.len())
    };
    let mut lines = render_heading(&heading, action, width, show_full);
    if !steps.is_empty() {
        let rendered = steps
            .iter()
            .map(|step| format!("{} {}", plan_step_marker(step.status), step.label))
            .collect::<Vec<_>>();
        let dim = Style::default().fg(Color::DarkGray);
        push_activity_body(
            &mut lines,
            rendered.iter().map(String::as_str),
            width,
            show_full,
            |line| plan_step_style(line, show_full),
            dim,
            dim,
        );
    }
    lines
}

fn render_heading(heading: &str, prefix: &str, width: u16, show_full: bool) -> Vec<Line<'static>> {
    if show_full {
        render_full_input(heading, prefix, width)
    } else {
        render_compact_input(heading, prefix, width)
    }
}

fn file_change_description(change: &FileChange) -> String {
    let path = display_path(Path::new(&change.path));
    match &change.kind {
        FileChangeKind::Renamed { to } => {
            format!("{path} to {}", display_path(Path::new(to)))
        }
        _ => path,
    }
}

fn file_change_verb(kind: &FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Added => "Added",
        FileChangeKind::Modified => "Edited",
        FileChangeKind::Deleted => "Deleted",
        FileChangeKind::Renamed { .. } => "Renamed",
    }
}

fn plan_step_marker(status: PlanStepStatus) -> &'static str {
    match status {
        PlanStepStatus::Pending => "○",
        PlanStepStatus::InProgress => "▸",
        PlanStepStatus::Completed => "✓",
    }
}

fn plan_step_style(line: &str, show_full: bool) -> Style {
    if line.starts_with("✓ ") {
        Style::default().fg(Color::Rgb(163, 190, 140))
    } else if line.starts_with("▸ ") || show_full {
        Style::default()
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn push_activity_body<'a>(
    lines: &mut Vec<Line<'static>>,
    source_lines: impl Iterator<Item = &'a str>,
    width: u16,
    show_full: bool,
    line_style: impl Fn(&str) -> Style,
    indent_style: Style,
    more_style: Style,
) {
    let mut hidden = 0usize;
    let mut visible_count = 0usize;
    for raw_line in source_lines {
        if !show_full && visible_count >= 3 {
            hidden += 1;
            continue;
        }
        visible_count += 1;
        let style = line_style(raw_line);
        let rendered = if show_full {
            wrap_with_indent(raw_line, width, ACTIVITY_INDENT, ACTIVITY_INDENT)
        } else {
            vec![truncate_with_ellipsis(raw_line, width.saturating_sub(2))]
        };
        lines.extend(rendered.into_iter().map(|line| {
            Line::from(vec![
                Span::styled(ACTIVITY_INDENT, indent_style),
                Span::styled(line, style),
            ])
        }));
    }
    if hidden > 0 {
        let line_label = if hidden == 1 { "line" } else { "lines" };
        lines.push(Line::from(vec![
            Span::styled(ACTIVITY_INDENT, indent_style),
            Span::styled(
                format!("+ {hidden} {line_label} (ctrl+t to expand)"),
                more_style,
            ),
        ]));
    }
}

fn diff_line_style(line: &str) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(Color::Rgb(163, 190, 140))
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(Color::Rgb(191, 97, 106))
    } else if line.starts_with("@@") {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default()
    }
}

/// Returns the label shown in front of an activity's input, or `None` for activities
/// that render without one.
fn activity_action(activity: &AgentActivity) -> Option<&'static str> {
    Some(match &activity.kind {
        AgentActivityKind::CommandExecution { .. } => match activity.status {
            None => "Run",
            Some(ActivityStatus::Running) => "Running",
            Some(ActivityStatus::Completed) => "Ran",
            Some(ActivityStatus::Failed) => "Failed to run",
            Some(ActivityStatus::Denied) => "Denied request to run",
            Some(ActivityStatus::Cancelled) => "Cancelled command",
        },
        AgentActivityKind::FileChange { changes } => match activity.status {
            None => "Edit",
            Some(ActivityStatus::Running) => "Editing",
            Some(ActivityStatus::Completed) => match changes.as_slice() {
                [change] => file_change_verb(&change.kind),
                _ => "Edited",
            },
            Some(ActivityStatus::Failed) => "Failed to edit",
            Some(ActivityStatus::Denied) => "Denied request to edit",
            Some(ActivityStatus::Cancelled) => "Cancelled edit",
        },
        AgentActivityKind::Search { .. } => match activity.status {
            None => "Search",
            Some(ActivityStatus::Running) => "Searching",
            Some(ActivityStatus::Completed) => "Searched",
            Some(ActivityStatus::Failed) => "Failed to search",
            Some(ActivityStatus::Denied) => "Denied request to search",
            Some(ActivityStatus::Cancelled) => "Cancelled search",
        },
        AgentActivityKind::Read { .. } => match activity.status {
            None | Some(ActivityStatus::Completed) => "Read",
            Some(ActivityStatus::Running) => "Reading",
            Some(ActivityStatus::Failed) => "Failed to read",
            Some(ActivityStatus::Denied) => "Denied request to read",
            Some(ActivityStatus::Cancelled) => "Cancelled read",
        },
        AgentActivityKind::Fetch { .. } => match activity.status {
            None => "Fetch",
            Some(ActivityStatus::Running) => "Fetching",
            Some(ActivityStatus::Completed) => "Fetched",
            Some(ActivityStatus::Failed) => "Failed to fetch",
            Some(ActivityStatus::Denied) => "Denied request to fetch",
            Some(ActivityStatus::Cancelled) => "Cancelled fetch",
        },
        AgentActivityKind::ToolCall { .. } | AgentActivityKind::McpCall { .. } => {
            match activity.status {
                None => "Call",
                Some(ActivityStatus::Running) => "Calling",
                Some(ActivityStatus::Completed) => "Called",
                Some(ActivityStatus::Failed) => "Failed to call",
                Some(ActivityStatus::Denied) => "Denied request to call",
                Some(ActivityStatus::Cancelled) => "Cancelled call",
            }
        }
        AgentActivityKind::Thinking { .. } => return None,
        AgentActivityKind::ContextCompaction { .. } => match activity.status {
            None | Some(ActivityStatus::Completed) => "Compacted",
            Some(ActivityStatus::Running) => "Compacting",
            Some(ActivityStatus::Failed) => "Failed to compact",
            Some(ActivityStatus::Denied) => "Denied request to compact",
            Some(ActivityStatus::Cancelled) => "Cancelled compaction",
        },
        AgentActivityKind::Plan { .. } => match activity.status {
            None | Some(ActivityStatus::Completed) => "Plan",
            Some(ActivityStatus::Running) => "Planning",
            Some(ActivityStatus::Failed) => "Failed plan",
            Some(ActivityStatus::Denied) => "Denied plan",
            Some(ActivityStatus::Cancelled) => "Cancelled plan",
        },
        AgentActivityKind::Subagent { .. } => match activity.status {
            None => "Subagent",
            Some(ActivityStatus::Running) => "Running subagent",
            Some(ActivityStatus::Completed) => "Ran subagent",
            Some(ActivityStatus::Failed) => "Failed subagent",
            Some(ActivityStatus::Denied) => "Denied subagent",
            Some(ActivityStatus::Cancelled) => "Cancelled subagent",
        },
    })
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

fn render_compact_input(input: &str, prefix: &str, width: u16) -> Vec<Line<'static>> {
    render_compact_styled_input(&activity_input_line(input, prefix), width, false)
}

fn render_compact_styled_input(
    input: &Line<'_>,
    width: u16,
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
    let mut spans = vec![Span::raw(ACTIVITY_INDENT)];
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
        return render_compact_styled_input(&source_lines[0], width, source_lines.len() > 1);
    }
    source_lines
        .iter()
        .enumerate()
        .flat_map(|(index, line)| {
            wrap_styled_line(line, width, index == 0, (ACTIVITY_INDENT, Style::default()))
        })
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

fn render_full_input(input: &str, prefix: &str, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, input_line) in input.lines().enumerate() {
        let source = if index == 0 {
            activity_input_line(input_line, prefix)
        } else {
            Line::raw(input_line.to_owned())
        };
        lines.extend(wrap_styled_line(
            &source,
            width,
            index == 0,
            (ACTIVITY_INDENT, Style::default()),
        ));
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
                display_command: None,
                output: None,
                exit_code: Some(0),
            },
        }
    }

    #[test]
    fn adapter_display_text_controls_command_rendering() {
        let command = "/bin/zsh -lc 'printf \"hello world\"'";
        let display = "printf \"hello world\"";
        let activity = AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::CommandExecution {
                command: command.to_owned(),
                display_command: Some(display.to_owned()),
                output: None,
                exit_code: Some(0),
            },
        };
        for show_full in [false, true] {
            assert_eq!(
                render_activity(&activity, 24, show_full),
                render_activity(&command_activity(display), 24, show_full)
            );
        }
    }

    #[test]
    fn shell_wrappers_stay_visible_without_an_adapter_display_override() {
        let command = "/bin/zsh -lc 'echo hello'";
        for show_full in [false, true] {
            let lines = render_activity(&command_activity(command), 80, show_full);
            assert_eq!(lines[0].to_string(), format!("  Ran {command}"));
        }
    }

    #[test]
    fn commands_have_shell_syntax_colors_and_a_bold_action() {
        let command = "printf '%s' \"$HOME\" | cat";
        let lines = render_activity(&command_activity(command), 80, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), format!("  Ran {command}"));
        assert_eq!(lines[0].spans[0].content, "  ");
        assert_eq!(lines[0].spans[0].style, Style::default());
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
            format!("Ran {command}")
        );
    }

    #[test]
    fn multiline_commands_expand_without_losing_their_text() {
        let command = "printf '%s' \"first\nsecond\"\necho done";
        let activity = command_activity(command);
        let compact = render_activity(&activity, 80, false);
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0].to_string(), "  Ran printf '%s' \"first...");

        let full = render_activity(&activity, 80, true);
        assert_eq!(
            full.iter().map(Line::to_string).collect::<Vec<_>>(),
            ["  Ran printf '%s' \"first", "  second\"", "  echo done"]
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
    fn file_change_headings_preserve_kind_and_status() {
        for (kind, completed) in [
            (FileChangeKind::Added, "Added src/file.rs"),
            (FileChangeKind::Modified, "Edited src/file.rs"),
            (FileChangeKind::Deleted, "Deleted src/file.rs"),
            (
                FileChangeKind::Renamed {
                    to: "src/renamed.rs".to_owned(),
                },
                "Renamed src/file.rs to src/renamed.rs",
            ),
        ] {
            let activity = AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    changes: vec![t2code_harness::FileChange {
                        path: "src/file.rs".to_owned(),
                        kind,
                        diff: String::new(),
                    }],
                },
            };
            for show_full in [false, true] {
                let lines = render_activity(&activity, 80, show_full);
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0].to_string(), format!("  {completed}"));
            }
        }
        for (status, expected) in [
            (None, "Edit"),
            (Some(ActivityStatus::Running), "Editing"),
            (Some(ActivityStatus::Failed), "Failed to edit"),
            (Some(ActivityStatus::Denied), "Denied request to edit"),
        ] {
            let activity = AgentActivity {
                status,
                kind: AgentActivityKind::FileChange {
                    changes: vec![t2code_harness::FileChange {
                        path: "src/main.rs".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: String::new(),
                    }],
                },
            };
            assert_eq!(
                render_activity(&activity, 80, false)[0].to_string(),
                format!("  {expected} src/main.rs")
            );
        }
    }

    #[test]
    fn file_change_headings_shorten_paths_inside_home() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let home = std::path::PathBuf::from(home);
        let activity = AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::FileChange {
                changes: vec![t2code_harness::FileChange {
                    path: home.join("src/main.rs").display().to_string(),
                    kind: FileChangeKind::Renamed {
                        to: home.join("src/lib.rs").display().to_string(),
                    },
                    diff: String::new(),
                }],
            },
        };

        assert_eq!(
            render_activity(&activity, 80, false)[0].to_string(),
            "  Renamed ~/src/main.rs to ~/src/lib.rs"
        );
    }

    #[test]
    fn multi_file_change_renders_summary_in_compact_and_diffs_in_full() {
        let activity = AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::FileChange {
                changes: vec![
                    FileChange {
                        path: "src/new.rs".to_owned(),
                        kind: FileChangeKind::Added,
                        diff: "+pub fn added() {}".to_owned(),
                    },
                    FileChange {
                        path: "src/lib.rs".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: "-old\n+new".to_owned(),
                    },
                ],
            },
        };

        let compact = render_activity(&activity, 80, false)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            compact,
            [
                "  Edited 2 files",
                "  Added src/new.rs",
                "  Edited src/lib.rs"
            ]
        );

        let full = render_activity(&activity, 80, true)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            full,
            [
                "  Edited 2 files",
                "    Added src/new.rs",
                "    +pub fn added() {}",
                "    Edited src/lib.rs",
                "    -old",
                "    +new",
            ]
        );
    }

    #[test]
    fn plan_activity_renders_progress_and_step_indicators() {
        let activity = AgentActivity {
            status: Some(ActivityStatus::Running),
            kind: AgentActivityKind::Plan {
                steps: vec![
                    PlanStep {
                        label: "Inspect harness types".to_owned(),
                        status: PlanStepStatus::Completed,
                    },
                    PlanStep {
                        label: "Update TUI rendering".to_owned(),
                        status: PlanStepStatus::InProgress,
                    },
                    PlanStep {
                        label: "Run tests".to_owned(),
                        status: PlanStepStatus::Pending,
                    },
                    PlanStep {
                        label: "Open PR".to_owned(),
                        status: PlanStepStatus::Pending,
                    },
                ],
            },
        };

        let compact = render_activity(&activity, 80, false)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            compact,
            [
                "  Planning (1/4)",
                "  ✓ Inspect harness types",
                "  ▸ Update TUI rendering",
                "  ○ Run tests",
                "  + 1 line (ctrl+t to expand)",
            ]
        );

        let full = render_activity(&activity, 80, true)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            full,
            [
                "  Planning (1/4)",
                "    ✓ Inspect harness types",
                "    ▸ Update TUI rendering",
                "    ○ Run tests",
                "    ○ Open PR",
            ]
        );
    }

    #[test]
    fn subagent_activity_renders_name_task_and_output() {
        let activity = AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::Subagent {
                name: "explorer".to_owned(),
                task: "Find all activity callers".to_owned(),
                output: Some("Found 4 files".to_owned()),
            },
        };

        let rendered = render_activity(&activity, 80, false)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                "  Ran subagent explorer Find all activity callers",
                "  Found 4 files",
            ]
        );
    }
}
