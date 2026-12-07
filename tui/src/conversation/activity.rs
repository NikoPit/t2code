use std::sync::LazyLock;

use ratatui::{
    layout::Size,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use ratatui_image::{Resize, picker::Picker, protocol::Protocol};
use syntect::{
    easy::HighlightLines,
    highlighting::{FontStyle, ThemeSet},
    parsing::SyntaxSet,
};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChangeKind, ImageSource,
};

use super::super::wrapping::{
    ACTIVITY_INDENT, ellipsis_line, truncate_with_ellipsis, wrap_styled_line, wrap_with_indent,
};

pub(super) fn render_activity(
    activity: &AgentActivity,
    width: u16,
    show_full: bool,
) -> Vec<Line<'static>> {
    if let AgentActivityKind::Image { source } = &activity.kind {
        return image_fallback(source, width);
    }

    let action = activity_action(activity);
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
        AgentActivityKind::FileChange { change } => {
            let description = match &change.kind {
                FileChangeKind::Renamed { to } => format!("{} to {to}", change.path),
                _ => change.path.clone(),
            };
            let heading = format!("{action} {description}");
            let mut lines = if show_full {
                render_full_input(&heading, action, width)
            } else {
                render_compact_input(&heading, action, width)
            };
            if !change.diff.is_empty() {
                let diff_lines = change
                    .diff
                    .lines()
                    .filter(|line| show_full || !line.starts_with("@@"))
                    .collect::<Vec<_>>();
                let hidden = if show_full {
                    0
                } else {
                    diff_lines.len().saturating_sub(3)
                };
                for diff_line in diff_lines
                    .iter()
                    .take(if show_full { usize::MAX } else { 3 })
                {
                    let style = diff_line_style(diff_line);
                    let rendered = if show_full {
                        wrap_with_indent(diff_line, width, ACTIVITY_INDENT, ACTIVITY_INDENT)
                    } else {
                        vec![truncate_with_ellipsis(diff_line, width.saturating_sub(2))]
                    };
                    lines.extend(rendered.into_iter().map(|line| {
                        Line::from(vec![
                            Span::styled(ACTIVITY_INDENT, Style::default()),
                            Span::styled(line, style),
                        ])
                    }));
                }
                if hidden > 0 {
                    let line_label = if hidden == 1 { "line" } else { "lines" };
                    lines.push(Line::from(vec![
                        Span::raw(ACTIVITY_INDENT),
                        Span::styled(
                            format!("+ {hidden} {line_label} (ctrl+t to expand)"),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]));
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
        AgentActivityKind::Image { .. } => unreachable!(),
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
        let mut output_lines = Vec::new();
        for line in output.lines() {
            if show_full {
                output_lines.extend(wrap_with_indent(
                    line,
                    width,
                    ACTIVITY_INDENT,
                    ACTIVITY_INDENT,
                ));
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
                Span::styled(ACTIVITY_INDENT, output_style),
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
                Span::styled(ACTIVITY_INDENT, output_style),
                Span::styled(
                    format!("+ {hidden_line_count} {line_label} (ctrl+t to expand)"),
                    output_style,
                ),
            ]));
        }
    }

    lines
}

pub(super) fn image_protocol(
    source: &ImageSource,
    picker: &Picker,
    width: u16,
) -> Option<Protocol> {
    use base64::{Engine, prelude::BASE64_STANDARD};

    let image = match source {
        ImageSource::Path(path) => std::fs::read(path).ok().and_then(decode_image),
        ImageSource::Base64(data) => BASE64_STANDARD.decode(data).ok().and_then(decode_image),
        ImageSource::Unavailable => None,
    }?;
    let width = width.saturating_sub(2).min(64);
    if width == 0 {
        return None;
    }
    picker
        .new_protocol(image, Size::new(width, 16), Resize::Fit(None))
        .ok()
}

fn decode_image(bytes: Vec<u8>) -> Option<image::DynamicImage> {
    image::load_from_memory(&bytes)
        .ok()
        .or_else(|| decode_svg(&bytes))
}

fn decode_svg(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut options = resvg::usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    let tree = resvg::usvg::Tree::from_data(bytes, &options).ok()?;
    let size = tree.size();
    let scale = (2048.0 / size.width().max(size.height())).min(1.0);
    let width = (size.width() * scale).ceil() as u32;
    let height = (size.height() * scale).ceil() as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let image = image::RgbaImage::from_raw(width, height, pixmap.take())?;
    Some(image::DynamicImage::ImageRgba8(image))
}

fn image_fallback(source: &ImageSource, width: u16) -> Vec<Line<'static>> {
    let description = match source {
        ImageSource::Path(path) => format!("Image: {path}"),
        ImageSource::Base64(_) | ImageSource::Unavailable => "Image unavailable".to_owned(),
    };
    wrap_with_indent(&description, width, ACTIVITY_INDENT, ACTIVITY_INDENT)
        .into_iter()
        .map(|line| Line::raw(format!("{ACTIVITY_INDENT}{line}")))
        .collect()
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

fn activity_action(activity: &AgentActivity) -> &'static str {
    match &activity.kind {
        AgentActivityKind::CommandExecution { .. } => match activity.status {
            None => "Run",
            Some(ActivityStatus::Running) => "Running",
            Some(ActivityStatus::Completed) => "Ran",
            Some(ActivityStatus::Failed) => "Failed to run",
            Some(ActivityStatus::Denied) => "Denied request to run",
        },
        AgentActivityKind::FileChange { change } => match activity.status {
            None => "Edit",
            Some(ActivityStatus::Running) => "Editing",
            Some(ActivityStatus::Completed) => match &change.kind {
                FileChangeKind::Added => "Added",
                FileChangeKind::Modified => "Edited",
                FileChangeKind::Deleted => "Deleted",
                FileChangeKind::Renamed { .. } => "Renamed",
            },
            Some(ActivityStatus::Failed) => "Failed to edit",
            Some(ActivityStatus::Denied) => "Denied request to edit",
        },
        AgentActivityKind::ToolCall { .. }
        | AgentActivityKind::McpCall { .. }
        | AgentActivityKind::Image { .. } => match activity.status {
            None => "Call",
            Some(ActivityStatus::Running) => "Calling",
            Some(ActivityStatus::Completed) => "Called",
            Some(ActivityStatus::Failed) => "Failed to call",
            Some(ActivityStatus::Denied) => "Denied request to call",
        },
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

    #[test]
    fn image_sources_create_ratatui_image_protocols() {
        use std::io::Cursor;

        use base64::{Engine, prelude::BASE64_STANDARD};

        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            4,
            image::Rgb([200, 40, 20]),
        ));
        let mut encoded = Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let source = ImageSource::Base64(BASE64_STANDARD.encode(encoded.into_inner()));
        let protocol = image_protocol(&source, &Picker::halfblocks(), 80).unwrap();

        assert!(protocol.size().width > 0);
        assert!(protocol.size().height > 0);
    }

    #[test]
    fn svg_images_are_rasterized_with_their_colors() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2" fill="#e02040"/></svg>"##;
        let image = decode_svg(svg).unwrap().to_rgba8();

        assert_eq!(image.get_pixel(0, 0).0, [224, 32, 64, 255]);
    }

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
                    change: t2code_harness::FileChange {
                        path: "src/file.rs".to_owned(),
                        kind,
                        diff: String::new(),
                    },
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
                    change: t2code_harness::FileChange {
                        path: "src/main.rs".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: String::new(),
                    },
                },
            };
            assert_eq!(
                render_activity(&activity, 80, false)[0].to_string(),
                format!("  {expected} src/main.rs")
            );
        }
    }
}
