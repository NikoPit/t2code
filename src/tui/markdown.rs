use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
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

pub(crate) fn render(text: &str, width: u16, marker_style: Style) -> Vec<Line<'static>> {
    let text = strip_ansi_escapes::strip_str(text);
    let options = Options::new(CodexStyle).table_width(width.saturating_sub(2));
    let markdown = tui_markdown::from_str_with_options(&text, &options);
    let mut lines = Vec::new();

    for source_line in markdown.lines {
        let first_message_line = lines.is_empty();
        lines.extend(wrap_line(
            &source_line,
            width,
            first_message_line,
            marker_style,
        ));
    }

    lines
}

fn wrap_line(
    source: &Line<'_>,
    width: u16,
    first_message_line: bool,
    marker_style: Style,
) -> Vec<Line<'static>> {
    let max_width = usize::from(width).max(3);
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
    let mut current_width = UnicodeWidthChar::width('•').unwrap_or(1) + 1;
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
                marker_style,
                source.style,
                std::mem::take(&mut current),
            ));
            first_wrapped_line = false;
            current_width = 2;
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
                    marker_style,
                    source.style,
                    std::mem::take(&mut current),
                ));
                first_wrapped_line = false;
                current_width = 2;
            }
            append_char(&mut current, character, style);
            current_width += character_width;
            has_word = true;
        }
    }

    output.push(make_line(
        first_wrapped_line,
        marker_style,
        source.style,
        current,
    ));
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
    marker_style: Style,
    line_style: Style,
    content: Vec<(String, Style)>,
) -> Line<'static> {
    let indent = if first_message_line { "• " } else { "  " };
    let mut spans = vec![if first_message_line {
        Span::styled(indent.to_owned(), marker_style)
    } else {
        Span::raw(indent.to_owned())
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
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Line,
    };

    use super::render;

    #[test]
    fn renders_markdown_styles_lists_and_hanging_indentation() {
        let lines = render(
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
            let lines = render(source, 80, Style::default());
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].to_string(), "• Heading");
            assert_eq!(lines[0].style.add_modifier, modifiers);
            assert_eq!(lines[0].style.bg, None);
        }
    }

    #[test]
    fn inline_code_and_links_use_accent_colors_without_backgrounds() {
        let lines = render(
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
    fn fenced_code_is_highlighted_without_fences_or_solid_backgrounds() {
        let lines = render(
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
        let lines = render("**abcdefghijklmno**", 10, Style::default());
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
        let lines = render(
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
