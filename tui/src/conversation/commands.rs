#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Model,
    Quota,
}

impl Command {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Model => "/model",
            Self::Quota => "/quota",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Model => "Select model and reasoning effort",
            Self::Quota => "View account quota and usage limits",
        }
    }
}

const COMMANDS: [Command; 2] = [Command::Model, Command::Quota];

pub(super) fn parse(input: &str) -> Option<Command> {
    match input.trim() {
        "/model" => Some(Command::Model),
        "/quota" => Some(Command::Quota),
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
    fn parses_commands_without_arguments() {
        assert_eq!(parse("/model"), Some(Command::Model));
        assert_eq!(parse("  /model  "), Some(Command::Model));
        assert_eq!(parse("/model gpt"), None);
        assert_eq!(parse("/quota"), Some(Command::Quota));
        assert_eq!(parse("  /quota  "), Some(Command::Quota));
        assert_eq!(parse("/quota now"), None);
    }

    #[test]
    fn suggests_and_completes_matching_commands() {
        assert_eq!(
            suggestions("/mo").collect::<Vec<_>>(),
            [(Command::Model, "Select model and reasoning effort")]
        );
        assert_eq!(
            suggestions("/qu").collect::<Vec<_>>(),
            [(Command::Quota, "View account quota and usage limits")]
        );
        assert_eq!(complete("/mo"), Some("/model"));
        assert_eq!(complete("/qu"), Some("/quota"));
        assert_eq!(complete("/model"), None);
        assert_eq!(complete("/quota"), None);
        assert_eq!(complete("/unknown"), None);
    }
}
