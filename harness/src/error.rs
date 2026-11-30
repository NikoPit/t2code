use std::fmt;

/// Backend-independent failures that the app can present to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessError {
    ThreadBusy,
    ThreadInUse,
    Disconnected,
    Timeout,
    /// An unclassified failure, retaining the backend's error details.
    Other(String),
}

impl fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ThreadBusy => "This conversation already has a run in progress.",
            Self::ThreadInUse => "This conversation is already open in another session.",
            Self::Disconnected => "The agent disconnected.",
            Self::Timeout => "The agent did not respond in time.",
            Self::Other(message) => message,
        })
    }
}

impl std::error::Error for HarnessError {}
