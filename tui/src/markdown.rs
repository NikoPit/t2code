use super::wrapping::{ASSISTANT_MARKER, wrap_styled_line};
use pulldown_cmark::{Event, Options as ParseOptions, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Text},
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

fn parse_options() -> ParseOptions {
    let mut parse_opts = ParseOptions::empty();
    parse_opts.insert(ParseOptions::ENABLE_STRIKETHROUGH);
    parse_opts.insert(ParseOptions::ENABLE_TASKLISTS);
    parse_opts.insert(ParseOptions::ENABLE_HEADING_ATTRIBUTES);
    parse_opts.insert(ParseOptions::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    parse_opts.insert(ParseOptions::ENABLE_SUPERSCRIPT);
    parse_opts.insert(ParseOptions::ENABLE_SUBSCRIPT);
    parse_opts.insert(ParseOptions::ENABLE_MATH);
    parse_opts.insert(ParseOptions::ENABLE_FOOTNOTES);
    parse_opts.insert(ParseOptions::ENABLE_DEFINITION_LIST);
    parse_opts.insert(ParseOptions::ENABLE_GFM);
    parse_opts.insert(ParseOptions::ENABLE_TABLES);
    parse_opts
}

fn render_markdown<'a>(text: &'a str, width: u16, destinations: &mut Vec<String>) -> Text<'a> {
    let options = Options::new(CodexStyle).table_width(width.saturating_sub(2));
    let mut link_depth = 0usize;
    let mut in_table = false;
    let mut image_depth = 0;
    let events = Parser::new_ext(text, parse_options()).flat_map(|event| {
        let mut anchor = None;
        let event = match event {
            Event::Start(Tag::Table(_)) => {
                in_table = true;
                event
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                event
            }
            Event::Start(Tag::Image { ref dest_url, .. }) => {
                if image_depth == 0 && !in_table {
                    destinations.push(dest_url.to_string());
                }
                image_depth += 1;
                event
            }
            Event::End(TagEnd::Image) => {
                // Carry the destination through the text renderer beside its caption.
                // Tables must retain their measured cell widths and row boundaries.
                image_depth -= 1;
                if image_depth == 0 && !in_table {
                    anchor = Some(Event::Text("\0".into()));
                }
                event
            }
            Event::Start(tag @ Tag::Link { .. }) => {
                link_depth += 1;
                Event::Start(tag)
            }
            Event::End(TagEnd::Link) => {
                link_depth = link_depth.saturating_sub(1);
                // Pop link inline style without emitting ` (destination)`.
                Event::End(TagEnd::Emphasis)
            }
            Event::Code(code) if link_depth > 0 => Event::Text(code),
            other => other,
        };
        std::iter::once(event).chain(anchor)
    });
    options.render_events(events)
}

#[derive(Default)]
pub(crate) struct RenderedMarkdown {
    pub lines: Vec<Line<'static>>,
    pub source_ranges: Vec<Range<usize>>,
    pub logical_text: String,
    /// Each preview follows the wrapped lines of its caption.
    pub images: Vec<(usize, String)>,
}

pub(crate) fn render(text: &str, width: u16, marker_style: Style) -> RenderedMarkdown {
    let mut text = strip_ansi_escapes::strip_str(text);
    text.retain(|ch| ch != '\0');
    let mut destinations = Vec::new();
    let markdown = render_markdown(&text, width, &mut destinations);
    let mut destinations = destinations.into_iter();
    let mut rendered = RenderedMarkdown::default();
    let RenderedMarkdown {
        lines,
        source_ranges,
        logical_text,
        images,
    } = &mut rendered;

    for (line_index, mut source_line) in markdown.lines.into_iter().enumerate() {
        let span_count = source_line.spans.len();
        source_line.spans.retain(|span| span.content != "\0");
        let image_count = span_count - source_line.spans.len();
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
        images.extend(
            destinations
                .by_ref()
                .take(image_count)
                .map(|url| (lines.len(), url)),
        );
    }

    rendered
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
    for event in Parser::new_ext(&text, parse_options()) {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                active_link = Some((dest_url.into_string(), String::new()));
            }
            Event::Text(label) | Event::Code(label) => {
                if let Some((_, text)) = &mut active_link {
                    text.push_str(&label);
                }
            }
            Event::SoftBreak => {
                if let Some((_, text)) = &mut active_link {
                    text.push(' ');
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
            let content = span.content.as_ref();
            if let Some(url) = links
                .iter()
                .find_map(|(label, url)| {
                    (!label.is_empty() && content.contains(label.as_str())
                        || !url.is_empty() && content.contains(url.as_str()))
                    .then_some(url)
                })
                .or_else(|| {
                    (!content.trim().is_empty())
                        .then(|| {
                            links
                                .iter()
                                .find_map(|(label, url)| label.contains(content).then_some(url))
                        })
                        .flatten()
                })
            {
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
    // Check for a bare URL within the word at the cursor. This handles URLs that
    // weren't parsed as markdown links — for example because a non-ASCII character
    // (like a full-width colon) immediately precedes the scheme.
    for scheme in ["https://", "http://", "file://"] {
        if let Some(scheme_start) = candidate.find(scheme) {
            return Some(candidate[scheme_start..].to_owned());
        }
    }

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
    use super::RenderedMarkdown;
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Line,
    };
    use std::path::Path;

    #[test]
    fn previews_follow_wrapped_captions_and_ignore_code_and_tables() {
        let source = "![a long caption][ref] ![b](b.jpg)\n\nAfter\n\n`![code](c.png)`\n\n| Picture |\n| --- |\n| ![d](d.png) |\n\n[ref]: a.png";
        let rendered = super::render(source, 18, Style::default());
        let after = rendered
            .lines
            .iter()
            .position(|line| line.to_string().contains("After"))
            .unwrap();
        assert!(after > 2);
        assert_eq!(
            rendered.images,
            [
                (after - 1, "a.png".to_owned()),
                (after - 1, "b.jpg".to_owned())
            ]
        );
        assert!(
            rendered
                .logical_text
                .starts_with("[img] a long caption [img] b\n\nAfter")
        );
        assert!(!rendered.logical_text.contains('\0'));
    }

    #[test]
    fn renders_markdown_styles_lists_and_hanging_indentation() {
        let RenderedMarkdown { lines, .. } = super::render(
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
            let RenderedMarkdown { lines, .. } = super::render(source, 80, Style::default());
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].to_string(), "• Heading");
            assert_eq!(lines[0].style.add_modifier, modifiers);
            assert_eq!(lines[0].style.bg, None);
        }
    }

    #[test]
    fn inline_code_and_links_use_accent_colors_without_backgrounds() {
        let RenderedMarkdown {
            lines,
            logical_text,
            ..
        } = super::render(
            "`code` and [docs](https://example.com)",
            80,
            Style::default(),
        );
        assert_eq!(lines[0].to_string(), "• code and docs");
        assert_eq!(logical_text, "code and docs");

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
            .find(|span| span.content.as_ref() == "docs")
            .unwrap();
        assert_eq!(link.style.fg, Some(Color::Cyan));
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn links_render_only_their_label_and_preserve_surrounding_styles() {
        let RenderedMarkdown {
            lines,
            logical_text,
            ..
        } = super::render(
            "See [foo](bar), [**bold**](https://example.com), [`src/lib.rs`](file:///src/lib.rs), and <https://example.org>.",
            120,
            Style::default(),
        );
        assert_eq!(
            lines[0].to_string(),
            "• See foo, bold, src/lib.rs, and https://example.org."
        );
        assert_eq!(
            logical_text,
            "See foo, bold, src/lib.rs, and https://example.org."
        );

        for label in ["foo", "bold", "src/lib.rs", "https://example.org"] {
            let span = lines[0]
                .spans
                .iter()
                .find(|span| span.content.as_ref() == label)
                .unwrap();
            assert_eq!(span.style.fg, Some(Color::Cyan));
            assert!(span.style.add_modifier.contains(Modifier::UNDERLINED));
        }

        let bold_span = lines[0]
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "bold")
            .unwrap();
        assert!(bold_span.style.add_modifier.contains(Modifier::BOLD));

        let trailing = lines[0].spans.last().unwrap();
        assert_eq!(trailing.content.as_ref(), ".");
        assert!(!trailing.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn links_in_tables_measure_only_the_label_width() {
        let RenderedMarkdown { lines, .. } = super::render(
            "| File | Note |\n| --- | --- |\n| [foo](https://example.com/a/very/long/path) | ok |",
            40,
            Style::default(),
        );
        let text = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        assert!(
            text.iter()
                .all(|line| !line.contains("https://example.com"))
        );
        assert!(text.iter().any(|line| line.contains("│ foo  │ ok   │")));
    }

    #[test]
    fn link_at_returns_the_url_for_rendered_link_labels() {
        let source = "[docs](https://example.com) and [`src/main.rs`](file:///src/main.rs)";
        let RenderedMarkdown { lines, .. } = super::render(source, 80, Style::default());
        let line = &lines[0];
        assert_eq!(line.to_string(), "• docs and src/main.rs");

        for (label, expected_url) in [
            ("docs", "https://example.com"),
            ("src/main.rs", "file:///src/main.rs"),
        ] {
            let mut start = 0;
            let mut position = None;
            for span in &line.spans {
                if span.content.as_ref() == label {
                    position = Some(start as u16);
                    break;
                }
                start += unicode_width::UnicodeWidthStr::width(span.content.as_ref());
            }
            assert_eq!(
                super::link_at(source, line, position.unwrap(), Path::new(".")),
                Some(expected_url.to_owned())
            );
        }
    }

    #[test]
    fn link_at_detects_bare_https_url_in_plain_text() {
        // A URL preceded by a full-width colon is not parsed as a GFM autolink, so it
        // appears in the rendered line as plain text. link_at should still return it.
        let source = "PR opened: https://github.com/example/repo/pull/1";
        let line = Line::from(source);
        // cursor on the 'h' of 'https'
        let col = "PR opened: ".chars().count() as u16;
        assert_eq!(
            super::link_at(source, &line, col, Path::new(".")),
            Some("https://github.com/example/repo/pull/1".to_owned())
        );
    }

    #[test]
    fn link_at_detects_bare_url_after_fullwidth_punctuation() {
        let source = "PR\u{ff1a}https://example.com/path";
        let line = Line::from(source);
        // cursor on 'h' of https
        let col = "PR\u{ff1a}".chars().count() as u16;
        assert_eq!(
            super::link_at(source, &line, col, Path::new(".")),
            Some("https://example.com/path".to_owned())
        );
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
        let RenderedMarkdown { lines, .. } = super::render(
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
        let RenderedMarkdown { lines, .. } =
            super::render("**abcdefghijklmno**", 10, Style::default());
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
        let RenderedMarkdown { lines, .. } = super::render(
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
