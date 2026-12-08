use super::wrapping::{ASSISTANT_MARKER, wrap_styled_line};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::Line,
};
use std::ops::Range;
use std::path::Path;
use tui_markdown::{Options, StyleSheet};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy)]
struct CodexStyle;

impl StyleSheet for CodexStyle {
    fn heading(&self, level: u8) -> Style {
        let modifiers = match level {
            1 => Modifier::BOLD | Modifier::UNDERLINED,
            2 => Modifier::BOLD,
            3 => Modifier::BOLD | Modifier::ITALIC,
            _ => Modifier::ITALIC,
        };
        Style::default().add_modifier(modifiers)
    }

    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }

    fn code(&self) -> Style {
        Style::default().fg(Color::Cyan)
    }

    fn code_block_fence(&self) -> &str {
        ""
    }

    fn link(&self) -> Style {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::UNDERLINED)
    }
}

pub(crate) fn render(
    text: &str,
    width: u16,
    marker_style: Style,
) -> (Vec<Line<'static>>, Vec<Range<usize>>, String) {
    let text = strip_ansi_escapes::strip_str(text);
    let options = Options::new(CodexStyle).table_width(width.saturating_sub(2));
    let markdown = tui_markdown::from_str_with_options(&text, &options);
    let mut lines = Vec::new();
    let mut source_ranges = Vec::new();
    let mut logical_text = String::new();

    for (line_index, source_line) in markdown.lines.into_iter().enumerate() {
        if line_index > 0 {
            logical_text.push('\n');
        }
        let source_text = source_line.to_string();
        let source_start = logical_text.len();
        logical_text.push_str(&source_text);
        let mut source_cursor = 0;
        let first_message_line = lines.is_empty();
        let wrapped = wrap_styled_line(
            &source_line,
            width,
            first_message_line,
            (ASSISTANT_MARKER, marker_style),
        );
        for line in &wrapped {
            let rendered = line.to_string();
            let content = rendered.get(2..).unwrap_or_default();
            let found = source_text[source_cursor..]
                .find(content)
                .map_or(source_cursor, |offset| source_cursor + offset);
            let end = found + content.len();
            source_ranges.push(source_start + found..source_start + end);
            source_cursor = end;
        }
        lines.extend(wrapped);
    }

    (lines, source_ranges, logical_text)
}

pub(crate) fn link_at(
    text: &str,
    line: &Line<'_>,
    column: u16,
    working_dir: &Path,
) -> Option<String> {
    let text = strip_ansi_escapes::strip_str(text);
    let mut links = Vec::new();
    let mut active_link: Option<(String, String)> = None;
    for event in Parser::new(&text) {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                active_link = Some((dest_url.into_string(), String::new()));
            }
            Event::Text(label) | Event::Code(label) => {
                if let Some((_, text)) = &mut active_link {
                    text.push_str(&label);
                }
            }
            Event::End(TagEnd::Link) => {
                if let Some((url, label)) = active_link.take() {
                    links.push((label, url));
                }
            }
            _ => {}
        }
    }

    let mut span_start = 0;
    let mut rendered_line = String::new();
    for span in &line.spans {
        rendered_line.push_str(&span.content);
        let span_width = span
            .content
            .chars()
            .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
            .sum::<usize>();
        if span.style.add_modifier.contains(Modifier::UNDERLINED)
            && usize::from(column) >= span_start
            && usize::from(column) < span_start + span_width
        {
            if let Some(url) = links.iter().find_map(|(label, url)| {
                (span.content.contains(label.as_str()) || span.content.contains(url.as_str()))
                    .then_some(url)
            }) {
                return Some(url.clone());
            }
        }
        span_start += span_width;
    }

    let column = usize::from(column);
    let prefix = rendered_line.chars().take(column).collect::<String>();
    let start = prefix
        .char_indices()
        .rev()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(index + ch.len_utf8()))
        .unwrap_or(0);
    let suffix = rendered_line.chars().skip(column).collect::<String>();
    let end = suffix
        .char_indices()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(column + index))
        .unwrap_or(rendered_line.len());
    let candidate = rendered_line.get(start..end)?.trim_matches(|ch: char| {
        matches!(
            ch,
            '`' | '*' | '_' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '.'
        )
    });
    let path_text = candidate.split(':').next().unwrap_or(candidate);
    let path = Path::new(path_text);
    if path.components().count() > 0 {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            working_dir.join(path)
        };
        if path.is_file() {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Line,
    };
    use std::path::Path;

    #[test]
    fn renders_markdown_styles_lists_and_hanging_indentation() {
        let (lines, _, _) = super::render(
            "**Bold** and *italic* with `code`\n\n- first item\n- second item",
            14,
            ratatui::style::Style::default(),
        );
        let text = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("Bold"));
        assert!(text.contains("italic"));
        assert!(text.contains("code"));
        assert!(text.contains("first item"));
        assert!(text.contains("second"));
        assert!(text.contains("item"));

        let bold = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.as_ref() == "Bold")
            .unwrap();
        let italic = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.as_ref() == "italic")
            .unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert!(italic.style.add_modifier.contains(Modifier::ITALIC));

        assert_eq!(lines[0].spans[0].content, "• ");
        assert!(lines[1].spans[0].content.starts_with("  "));
    }

    #[test]
    fn headings_use_codex_modifiers_without_markers_or_backgrounds() {
        for (source, modifiers) in [
            ("# Heading", Modifier::BOLD | Modifier::UNDERLINED),
            ("## Heading", Modifier::BOLD),
            ("### Heading", Modifier::BOLD | Modifier::ITALIC),
            ("#### Heading", Modifier::ITALIC),
            ("##### Heading", Modifier::ITALIC),
            ("###### Heading", Modifier::ITALIC),
        ] {
            let (lines, _, _) = super::render(source, 80, Style::default());
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].to_string(), "• Heading");
            assert_eq!(lines[0].style.add_modifier, modifiers);
            assert_eq!(lines[0].style.bg, None);
        }
    }

    #[test]
    fn inline_code_and_links_use_accent_colors_without_backgrounds() {
        let (lines, _, _) = super::render(
            "`code` and [docs](https://example.com)",
            80,
            Style::default(),
        );
        let code = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.as_ref() == "code")
            .unwrap();
        assert_eq!(code.style.fg, Some(Color::Cyan));
        assert_eq!(code.style.bg, None);

        let link = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains("docs"))
            .unwrap();
        assert_eq!(link.style.fg, Some(Color::Cyan));
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn link_at_returns_the_url_for_link_label_and_destination() {
        let source = "[docs](https://example.com)";
        let (lines, _, _) = super::render(source, 80, Style::default());
        let line = &lines[0];
        let mut start = 0;
        let mut positions = Vec::new();
        for span in &line.spans {
            if span.content.contains("docs") || span.content.contains("https://example.com") {
                positions.push(start as u16);
            }
            start += unicode_width::UnicodeWidthStr::width(span.content.as_ref());
        }

        for position in positions {
            assert_eq!(
                super::link_at(source, line, position, Path::new(".")),
                Some("https://example.com".to_owned())
            );
        }
    }

    #[test]
    fn link_at_resolves_existing_relative_file_paths() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let source = "See src/main.rs:12 for details";
        let line = Line::from(source);

        assert_eq!(
            super::link_at(source, &line, 8, directory.path()),
            Some(
                directory
                    .path()
                    .join("src/main.rs")
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn fenced_code_is_highlighted_without_fences_or_solid_backgrounds() {
        let (lines, _, _) = super::render(
            "```rust\nfn main() {\n    println!(\"hello\");\n}\n```",
            80,
            Style::default(),
        );
        let text = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        assert_eq!(text, ["• fn main() {", "      println!(\"hello\");", "  }"]);
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| { matches!(span.style.fg, Some(Color::Rgb(_, _, _))) })
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| { matches!(span.style.bg, None | Some(Color::Reset)) })
        );
    }

    #[test]
    fn wrapping_keeps_inline_styles_and_only_one_assistant_marker() {
        let (lines, _, _) = super::render("**abcdefghijklmno**", 10, Style::default());
        assert_eq!(
            lines.iter().map(Line::to_string).collect::<Vec<_>>(),
            ["• abcdefgh", "  ijklmno"]
        );
        assert!(lines.iter().all(|line| line.width() <= 10));
        assert!(lines.iter().all(|line| {
            line.spans[1..]
                .iter()
                .all(|span| span.style.add_modifier.contains(Modifier::BOLD))
        }));
    }

    #[test]
    fn tables_reserve_space_for_the_assistant_indent() {
        let (lines, _, _) = super::render(
            "| Name | Notes |\n| --- | --- |\n| Widget | A long description that needs wrapping |",
            32,
            Style::default(),
        );
        assert!(lines.iter().all(|line| line.width() <= 32));
        assert!(lines.iter().any(|line| line.to_string().contains("Widget")));
        assert!(
            lines
                .iter()
                .any(|line| line.to_string().contains("wrapping"))
        );
    }
}
