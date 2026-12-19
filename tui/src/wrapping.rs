use std::path::Path;

use directories::BaseDirs;

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const ASSISTANT_MARKER: &str = "• ";
pub(crate) const ACTIVITY_INDENT: &str = "  ";

pub(crate) fn display_path(path: &Path) -> String {
    let home = BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    display_path_with_home(path, home.as_deref())
}

fn display_path_with_home(path: &Path, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return path.display().to_string();
    };

    let Ok(relative) = path.strip_prefix(home) else {
        return path.display().to_string();
    };
    if relative.as_os_str().is_empty() {
        "~".to_owned()
    } else {
        Path::new("~").join(relative).display().to_string()
    }
}

pub(crate) fn wrap_with_indent(
    text: &str,
    width: u16,
    initial_indent: &str,
    subsequent_indent: &str,
) -> Vec<String> {
    let width = usize::from(width)
        .max(UnicodeWidthStr::width(initial_indent).saturating_add(1))
        .max(UnicodeWidthStr::width(subsequent_indent).saturating_add(1));

    if text.is_empty() {
        return vec![initial_indent.to_owned()];
    }

    textwrap::wrap(
        text,
        textwrap::Options::new(width)
            .initial_indent(initial_indent)
            .subsequent_indent(subsequent_indent),
    )
    .into_iter()
    .map(|line| line.into_owned())
    .collect()
}

pub(crate) fn truncate_with_ellipsis(text: &str, width: u16) -> String {
    if UnicodeWidthStr::width(text) <= usize::from(width) {
        return text.to_owned();
    }
    ellipsis_line(text, width)
}

pub(crate) fn ellipsis_line(text: &str, width: u16) -> String {
    let width = usize::from(width);
    if width <= 3 {
        return ".".repeat(width);
    }
    let (prefix, _) = text.unicode_truncate(width - 3);
    format!("{prefix}...")
}

pub(crate) fn wrap_styled_line(
    source: &Line<'_>,
    width: u16,
    first_message_line: bool,
    prefix: (&str, Style),
) -> Vec<Line<'static>> {
    let prefix_width = UnicodeWidthStr::width(prefix.0);
    let max_width = usize::from(width).max(prefix_width.saturating_add(1));
    let mut source_chars = Vec::new();
    for span in &source.spans {
        source_chars.extend(
            span.content
                .chars()
                .map(|character| (character, span.style)),
        );
    }

    let mut groups = Vec::<(bool, Vec<(char, Style)>)>::new();
    for (character, style) in source_chars {
        let is_whitespace = character.is_whitespace();
        if let Some((last_whitespace, characters)) = groups.last_mut()
            && *last_whitespace == is_whitespace
        {
            characters.push((character, style));
        } else {
            groups.push((is_whitespace, vec![(character, style)]));
        }
    }

    let mut output = Vec::new();
    let mut current = Vec::<(String, Style)>::new();
    let mut current_width = prefix_width;
    let mut has_word = false;
    let mut first_wrapped_line = first_message_line;
    let mut pending_whitespace = Vec::<(char, Style)>::new();

    for (is_whitespace, characters) in groups {
        if is_whitespace {
            if has_word {
                pending_whitespace = characters;
            } else {
                append_characters(&mut current, &characters);
                current_width += characters
                    .iter()
                    .map(|(character, _)| UnicodeWidthChar::width(*character).unwrap_or(0))
                    .sum::<usize>();
            }
            continue;
        }

        let whitespace_width = pending_whitespace
            .iter()
            .map(|(character, _)| UnicodeWidthChar::width(*character).unwrap_or(0))
            .sum::<usize>();
        let word_width = characters
            .iter()
            .map(|(character, _)| UnicodeWidthChar::width(*character).unwrap_or(0))
            .sum::<usize>();

        if has_word && current_width + whitespace_width + word_width > max_width {
            output.push(make_line(
                first_wrapped_line,
                prefix,
                source.style,
                std::mem::take(&mut current),
            ));
            first_wrapped_line = false;
            current_width = prefix_width;
            has_word = false;
        } else {
            append_characters(&mut current, &pending_whitespace);
            current_width += whitespace_width;
        }
        pending_whitespace.clear();

        for (character, style) in characters {
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if has_word && current_width + character_width > max_width {
                output.push(make_line(
                    first_wrapped_line,
                    prefix,
                    source.style,
                    std::mem::take(&mut current),
                ));
                first_wrapped_line = false;
                current_width = prefix_width;
            }
            append_char(&mut current, character, style);
            current_width += character_width;
            has_word = true;
        }
    }

    output.push(make_line(first_wrapped_line, prefix, source.style, current));
    output
}

fn append_characters(output: &mut Vec<(String, Style)>, characters: &[(char, Style)]) {
    for (character, style) in characters {
        append_char(output, *character, *style);
    }
}

fn append_char(output: &mut Vec<(String, Style)>, character: char, style: Style) {
    if let Some((text, last_style)) = output.last_mut()
        && *last_style == style
    {
        text.push(character);
    } else {
        output.push((character.to_string(), style));
    }
}

fn make_line(
    first_message_line: bool,
    prefix: (&str, Style),
    line_style: Style,
    content: Vec<(String, Style)>,
) -> Line<'static> {
    let (indent, style) = if first_message_line {
        (prefix.0.to_owned(), Some(prefix.1))
    } else {
        (" ".repeat(UnicodeWidthStr::width(prefix.0)), None)
    };
    let mut spans = vec![match style {
        Some(style) => Span::styled(indent, style),
        None => Span::raw(indent),
    }];
    spans.extend(
        content
            .into_iter()
            .map(|(text, style)| Span::styled(text, style)),
    );
    Line::from(spans).style(line_style)
}

#[cfg(test)]
mod tests {
    use super::{
        display_path, display_path_with_home, ellipsis_line, truncate_with_ellipsis,
        wrap_styled_line, wrap_with_indent,
    };
    use ratatui::{style::Style, text::Line};
    use std::path::Path;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn truncation_keeps_text_that_fits() {
        for (text, width) in [("", 0), ("hello", 5), ("你好", 4), ("👨‍👩‍👧‍👦", 2)]
        {
            assert_eq!(truncate_with_ellipsis(text, width), text);
        }
    }

    #[test]
    fn truncation_respects_narrow_widths() {
        for (width, expected) in [
            (0, ""),
            (1, "."),
            (2, ".."),
            (3, "..."),
            (4, "a..."),
            (7, "abcd..."),
        ] {
            assert_eq!(truncate_with_ellipsis("abcdefgh", width), expected);
        }
    }

    #[test]
    fn truncation_keeps_graphemes_whole() {
        for (text, width, expected) in [
            ("你好世界", 6, "你..."),
            ("e\u{301}abcdef", 4, "e\u{301}..."),
            ("👍🏽abcdef", 5, "👍🏽..."),
            ("👨‍👩‍👧‍👦abcdef", 5, "👨‍👩‍👧‍👦..."),
            ("👨‍👩‍👧‍👦abcdef", 4, "..."),
        ] {
            let truncated = truncate_with_ellipsis(text, width);
            assert_eq!(truncated, expected);
            assert!(UnicodeWidthStr::width(truncated.as_str()) <= usize::from(width));
        }
    }

    #[test]
    fn display_path_shortens_the_home_directory() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let home = Path::new(&home);
        assert_eq!(display_path(home), "~");
        assert_eq!(
            display_path(&home.join("projects/t2code")),
            "~/projects/t2code"
        );
        assert_eq!(
            display_path(Path::new("workspace/t2code")),
            "workspace/t2code"
        );
    }

    #[test]
    fn display_path_with_home_handles_missing_and_matching_homes() {
        let home = Path::new("/users/alice");
        assert_eq!(display_path_with_home(home, None), "/users/alice");
        assert_eq!(display_path_with_home(home, Some(home)), "~");
        assert_eq!(
            display_path_with_home(Path::new("/users/alice/projects/t2code"), Some(home)),
            "~/projects/t2code"
        );
        assert_eq!(
            display_path_with_home(Path::new("/other/t2code"), Some(home)),
            "/other/t2code"
        );
    }

    #[test]
    fn ellipsis_line_marks_hidden_lines_even_when_text_fits() {
        assert_eq!(ellipsis_line("short", 8), "short...");
        assert_eq!(ellipsis_line("", 8), "...");
    }

    #[test]
    fn wrapped_lines_use_the_requested_indentation() {
        assert_eq!(
            wrap_with_indent("I traced Ghostty. named", 13, "- ", "  "),
            ["- I traced", "  Ghostty.", "  named"]
        );
    }

    #[test]
    fn wrap_with_indent_clamps_width_by_display_width_for_wide_indents() {
        assert_eq!(wrap_with_indent("a b", 2, "你好", "  "), ["你好a", "  b"]);
        assert_eq!(
            wrap_with_indent("x y a b", 2, "  ", "你好"),
            ["  x y", "你好a", "你好b"]
        );
    }

    #[test]
    fn wrap_styled_line_tracks_prefix_width_on_continuation_lines() {
        let line_text = |line: &Line<'_>| -> String {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };

        let wrapped = wrap_styled_line(
            &Line::raw("abcd efgh ijkl"),
            8,
            true,
            ("    ", Style::default()),
        );
        let rendered: Vec<String> = wrapped.iter().map(line_text).collect();
        assert_eq!(rendered, ["    abcd", "    efgh", "    ijkl"]);
        assert!(
            rendered
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 8)
        );

        let wrapped =
            wrap_styled_line(&Line::raw("abcdefgh"), 8, true, ("你好 ", Style::default()));
        let rendered: Vec<String> = wrapped.iter().map(line_text).collect();
        assert_eq!(rendered, ["你好 abc", "     def", "     gh"]);
        assert!(
            rendered
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 8)
        );

        let wrapped = wrap_styled_line(&Line::raw("ab"), 1, true, ("    ", Style::default()));
        let rendered: Vec<String> = wrapped.iter().map(line_text).collect();
        assert_eq!(rendered, ["    a", "    b"]);
    }
}
