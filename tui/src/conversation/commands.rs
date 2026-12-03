#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Model,
}

pub(super) fn parse(input: &str) -> Option<Command> {
    match input.trim() {
        "/model" => Some(Command::Model),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, parse};

    #[test]
    fn parses_model_command_without_arguments() {
        assert_eq!(parse("/model"), Some(Command::Model));
        assert_eq!(parse("  /model  "), Some(Command::Model));
        assert_eq!(parse("/model gpt"), None);
    }
}
