use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) fn wrap_with_indent(
    text: &str,
    width: u16,
    initial_indent: &str,
    subsequent_indent: &str,
) -> Vec<String> {
    let width = usize::from(width)
        .max(initial_indent.chars().count().saturating_add(1))
        .max(subsequent_indent.chars().count().saturating_add(1));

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

pub(crate) fn wrap_styled_line(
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
    use super::wrap_with_indent;

    #[test]
    fn wrapped_lines_use_the_requested_indentation() {
        assert_eq!(
            wrap_with_indent("I traced Ghostty. named", 13, "- ", "  "),
            ["- I traced", "  Ghostty.", "  named"]
        );
    }
}
