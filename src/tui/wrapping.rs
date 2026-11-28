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
