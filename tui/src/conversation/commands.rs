#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Fork,
    Model,
    Permissions,
    Context,
}

impl Command {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Fork => "/fork",
            Self::Model => "/model",
            Self::Permissions => "/permissions",
            Self::Context => "/context",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Fork => "Fork this conversation",
            Self::Model => "Select model and reasoning effort",
            Self::Permissions => "Select permission mode",
            Self::Context => "Show context usage",
        }
    }
}

const COMMANDS: [Command; 4] = [
    Command::Fork,
    Command::Model,
    Command::Permissions,
    Command::Context,
];

pub(super) fn parse(input: &str) -> Option<Command> {
    match input.trim() {
        "/fork" => Some(Command::Fork),
        "/model" => Some(Command::Model),
        "/permissions" => Some(Command::Permissions),
        "/context" => Some(Command::Context),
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
    fn parses_permissions_command_without_arguments() {
        assert_eq!(parse("/permissions"), Some(Command::Permissions));
        assert_eq!(parse("  /permissions  "), Some(Command::Permissions));
        assert_eq!(parse("/permissions read_only"), None);
    }

    #[test]
    fn suggests_and_completes_matching_commands() {
        assert_eq!(
            suggestions("/mo").collect::<Vec<_>>(),
            [(Command::Model, "Select model and reasoning effort")]
        );
        assert_eq!(
            suggestions("/per").collect::<Vec<_>>(),
            [(Command::Permissions, "Select permission mode")]
        );
        assert_eq!(complete("/mo"), Some("/model"));
        assert_eq!(complete("/per"), Some("/permissions"));
        assert_eq!(complete("/model"), None);
        assert_eq!(complete("/permissions"), None);
        assert_eq!(complete("/unknown"), None);
    }
}
