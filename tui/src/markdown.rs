use super::wrapping::{ASSISTANT_MARKER, wrap_styled_line};
use ratatui::{
    style::{Color, Modifier, Style},
    text::Line,
};
use tui_markdown::{Options, StyleSheet};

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
        lines.extend(wrap_styled_line(
            &source_line,
            width,
            first_message_line,
            (ASSISTANT_MARKER, marker_style),
        ));
    }

    lines
}

pub(crate) fn remove_first_image_fallback(lines: &mut [Line<'static>]) -> Option<(usize, bool)> {
    for (line_index, line) in lines.iter_mut().enumerate() {
        let marker_index = line.spans.iter().position(|span| {
            span.content.starts_with("[img]")
                && span
                    .style
                    .add_modifier
                    .contains(Modifier::DIM | Modifier::ITALIC)
        });
        let Some(marker_index) = marker_index else {
            continue;
        };

        let mut spans = Vec::with_capacity(line.spans.len());
        for (span_index, span) in line.spans.drain(..).enumerate() {
            if span_index == marker_index {
                continue;
            }
            if span_index > marker_index
                && span
                    .style
                    .add_modifier
                    .contains(Modifier::DIM | Modifier::ITALIC)
            {
                continue;
            }
            spans.push(span);
        }
        line.spans = spans;
        let only_assistant_marker = line.to_string().trim() == ASSISTANT_MARKER.trim();
        return Some((line_index, only_assistant_marker));
    }
    None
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
    fn compares_markdown_image_fallback_with_literal_img_text() {
        let markdown_image = render("![Generated picture](generated.png)", 80, Style::default());
        let literal_text = render("[img] Generated picture", 80, Style::default());

        assert_eq!(markdown_image[0].to_string(), "• [img] Generated picture");
        assert_eq!(literal_text[0].to_string(), "• [img] Generated picture");
        assert!(markdown_image[0].spans.iter().any(|span| {
            span.content.starts_with("[img]")
                && span
                    .style
                    .add_modifier
                    .contains(Modifier::DIM | Modifier::ITALIC)
        }));
        assert!(literal_text[0].spans.iter().all(|span| {
            !span
                .style
                .add_modifier
                .contains(Modifier::DIM | Modifier::ITALIC)
        }));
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
