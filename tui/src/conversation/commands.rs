#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Model,
    Mcp,
}

impl Command {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Model => "/model",
            Self::Mcp => "/mcp",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Model => "Select model and reasoning effort",
            Self::Mcp => "List MCP tools seen in the current session",
        }
    }
}

const COMMANDS: [Command; 2] = [Command::Model, Command::Mcp];

pub(super) fn parse(input: &str) -> Option<Command> {
    match input.trim() {
        "/model" => Some(Command::Model),
        "/mcp" => Some(Command::Mcp),
        _ => None,
    }
}

pub(super) fn suggestions(input: &str) -> impl Iterator<Item = (Command, &'static str)> + '_ {
    let input = input.trim_start();
    COMMANDS.iter().copied().filter_map(move |command| {
        (input.starts_with('/') && command.name().starts_with(input) && input != command.name())
            .then_some((command, command.description()))
    })
}

pub(super) fn complete(input: &str) -> Option<&'static str> {
    suggestions(input).next().map(|(command, _)| command.name())
}

#[cfg(test)]
mod tests {
    use super::{Command, complete, parse, suggestions};

    #[test]
    fn parses_model_command_without_arguments() {
        assert_eq!(parse("/model"), Some(Command::Model));
        assert_eq!(parse("  /model  "), Some(Command::Model));
        assert_eq!(parse("/model gpt"), None);
    }

    #[test]
    fn suggests_and_completes_matching_commands() {
        assert_eq!(
            suggestions("/mo").collect::<Vec<_>>(),
            [(Command::Model, "Select model and reasoning effort")]
        );
        assert_eq!(complete("/mo"), Some("/model"));
        assert_eq!(complete("/model"), None);
        assert_eq!(complete("/unknown"), None);
    }
}
