use thiserror::Error;

/// Backend-independent failures that the app can present to the user.
///
/// Failures travel two channels, and a backend picks one per failure:
///
/// - **Structured.** [`crate::RunOutcome`] and [`crate::RunEvent`] carry a
///   `HarnessError` directly (`Failed`, `SteerRejected`), because the app
///   matches on the variant to decide what to tell the user. Emit a variant
///   whenever the app distinguishes the failure, and [`HarnessError::Other`]
///   when it does not.
/// - **Context.** [`crate::Harness`] methods and session command
///   acknowledgements return `anyhow::Result`. Backends attach detail with
///   anyhow context; the app recovers the structured cause by downcasting the
///   chain, as in [`HarnessError::is_not_installed`], so a classified failure
///   keeps its variant anywhere in the chain.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HarnessError {
    #[error("This harness is not installed.")]
    NotInstalled,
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

impl HarnessError {
    /// Returns `true` if `error` or any cause in its chain is [`HarnessError::NotInstalled`].
    pub fn is_not_installed(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref::<Self>(), Some(Self::NotInstalled))
    }
}
