use thiserror::Error;

/// Backend-independent failures that the app can present to the user.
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
    #[error("{}", format_quota_exceeded(message, resets_at.as_deref()))]
    QuotaExceeded {
        message: String,
        pool_id: Option<String>,
        meter_id: Option<String>,
        resets_at: Option<String>,
    },
    /// An unclassified failure, retaining the backend's error details.
    #[error("{0}")]
    Other(String),
}

fn format_quota_exceeded(message: &str, resets_at: Option<&str>) -> String {
    let base = if message.trim().is_empty() {
        "Quota exceeded"
    } else {
        message.trim()
    };
    match resets_at.filter(|value| !value.trim().is_empty()) {
        Some(resets_at) => format!("{base} (resets at {resets_at})"),
        None => base.to_owned(),
    }
}

impl HarnessError {
    /// Returns `true` if `error` or any cause in its chain is [`HarnessError::NotInstalled`].
    pub fn is_not_installed(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref::<Self>(), Some(Self::NotInstalled))
    }
}
