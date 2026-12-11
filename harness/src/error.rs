use thiserror::Error;

/// Backend-independent failures that the app can present to the user.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HarnessError {
    #[error("This conversation already has a run in progress.")]
    ThreadBusy,
    #[error("This conversation is already open in another session.")]
    ThreadInUse,
    #[error("The agent disconnected.")]
    Disconnected,
    #[error("The agent did not respond in time.")]
    Timeout,
    /// An unclassified failure, retaining the backend's error details.
    #[error("{0}")]
    Other(String),
}
