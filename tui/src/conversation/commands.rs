#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Command {
    Fork,
    Model,
    Context,
    Rename { title: String },
}

impl Command {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Fork => "/fork",
            Self::Model => "/model",
            Self::Context => "/context",
            Self::Rename { .. } => "/rename",
        }
    }

    fn description(&self) -> &'static str {
        match self {
            Self::Fork => "Fork this conversation",
            Self::Model => "Select model and reasoning effort",
            Self::Context => "Show context usage",
            Self::Rename { .. } => "Rename this conversation",
        }
    }
}

static COMMANDS: [Command; 4] = [
    Command::Fork,
    Command::Model,
    Command::Context,
    Command::Rename {
        title: String::new(),
    },
];

pub(super) fn parse(input: &str) -> Option<Command> {
    let input = input.trim();
    match input {
        "/fork" => Some(Command::Fork),
        "/model" => Some(Command::Model),
        "/context" => Some(Command::Context),
        _ => {
            let rest = input.strip_prefix("/rename")?;
            (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| Command::Rename {
                title: rest.trim().to_owned(),
            })
        }
    }
}

pub(super) fn suggestions(input: &str) -> impl Iterator<Item = (Command, &'static str)> + '_ {
    let input = input.trim_start();
    COMMANDS.iter().cloned().filter_map(move |command| {
        let name = command.name();
        if !input.starts_with('/') || !name.starts_with(input) || input == name {
            return None;
        }
        let description: &'static str = command.description();
        Some((command, description))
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
    fn parses_rename_command_with_and_without_a_title() {
        assert_eq!(
            parse("/rename Investigate OAuth timeout"),
            Some(Command::Rename {
                title: "Investigate OAuth timeout".to_owned()
            })
        );
        assert_eq!(
            parse("  /rename   Trimmed title  "),
            Some(Command::Rename {
                title: "Trimmed title".to_owned()
            })
        );
        assert_eq!(
            parse("/rename"),
            Some(Command::Rename {
                title: String::new()
            })
        );
        assert_eq!(parse("/renamed later"), None);
    }

    #[test]
    fn suggests_and_completes_matching_commands() {
        assert_eq!(
            suggestions("/mo").collect::<Vec<_>>(),
            [(Command::Model, "Select model and reasoning effort")]
        );
        assert_eq!(
            suggestions("/re").collect::<Vec<_>>(),
            [(
                Command::Rename {
                    title: String::new()
                },
                "Rename this conversation"
            )]
        );
        assert_eq!(complete("/mo"), Some("/model"));
        assert_eq!(complete("/re"), Some("/rename"));
        assert_eq!(complete("/model"), None);
        assert_eq!(complete("/unknown"), None);
    }
}
