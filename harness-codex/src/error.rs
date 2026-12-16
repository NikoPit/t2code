//! Classification of app-server and transport failures into `t2code`'s backend-agnostic errors.

use std::fmt;
use std::io::ErrorKind;

use serde_json::Value;
use t2code_harness::HarnessError;

/// An error object returned by the app server.
#[derive(Debug, Clone)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
    pub(crate) data: Option<Value>,
}

impl RpcError {
    /// Builds a transport failure for a connection that ended while a request was in flight.
    pub(crate) fn disconnected() -> Self {
        Self {
            code: 0,
            message: "the app server closed the connection".to_owned(),
            data: None,
        }
    }

    /// Text of the message plus any details the server attached, on one line.
    fn text(&self) -> String {
        let mut parts = vec![self.message.clone()];
        if let Some(data) = &self.data {
            collect_strings(data, &mut parts);
        }
        parts
            .iter()
            .map(|part| collapse_whitespace(part))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(": ")
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.text();
        if text.is_empty() {
            write!(formatter, "app server error {}", self.code)
        } else {
            write!(formatter, "{text}")
        }
    }
}

impl std::error::Error for RpcError {}

/// Returns whether the server reported a thread it has no stored history for.
///
/// Archiving and reading are idempotent in this harness, so a thread the app still lists but the
/// server no longer knows is not an error.
pub(crate) fn is_not_found(error: &RpcError) -> bool {
    let text = error.text().to_ascii_lowercase();
    text.contains("no rollout found")
        || text.contains("thread not found")
        || text.contains("session not found")
        || text.contains("unknown thread")
        || text.contains("invalid thread id")
        || text.contains("invalid session id")
}

/// Returns whether another client holds the thread this session asked to resume.
pub(crate) fn is_active_writer(error: &RpcError) -> bool {
    error
        .text()
        .to_ascii_lowercase()
        .contains("already has an active writer")
}

/// Returns whether the server rejected a request because a turn is already running.
pub(crate) fn is_active_turn(error: &RpcError) -> bool {
    error
        .text()
        .to_ascii_lowercase()
        .contains("already has an active turn")
}

/// Classifies app-server, I/O and timeout failures into backend-independent harness errors.
pub(crate) fn normalize(error: anyhow::Error) -> HarnessError {
    if let Some(harness_error) = error.downcast_ref::<HarnessError>() {
        return harness_error.clone();
    }
    if error.is::<tokio::time::error::Elapsed>() {
        return HarnessError::Timeout;
    }
    if let Some(rpc_error) = error.downcast_ref::<RpcError>() {
        if is_active_writer(rpc_error) {
            return HarnessError::ThreadInUse;
        }
        if is_active_turn(rpc_error) {
            return HarnessError::ThreadBusy;
        }
        return HarnessError::Other(format_single_line(&error));
    }
    if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
        match io_error.kind() {
            ErrorKind::NotFound => return HarnessError::NotInstalled,
            ErrorKind::TimedOut => return HarnessError::Timeout,
            ErrorKind::BrokenPipe
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof => return HarnessError::Disconnected,
            _ => {}
        }
    }
    HarnessError::Other(format_single_line(&error))
}

/// Formats an error chain onto one readable line, avoiding pretty-printed JSON newlines.
fn format_single_line(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(|cause| collapse_whitespace(&cause.to_string()))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(": ")
}

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                collect_strings(value, out);
            }
        }
        _ => {}
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(message: &str) -> RpcError {
        RpcError {
            code: -32600,
            message: message.to_owned(),
            data: None,
        }
    }

    #[test]
    fn classifies_a_second_client_on_the_same_thread_as_in_use() {
        let error = anyhow::Error::from(rpc(
            "thread 01a27dc6-8d62-7432-87de-c76d90926eff already has an active writer",
        ));
        assert_eq!(normalize(error), HarnessError::ThreadInUse);
    }

    #[test]
    fn classifies_an_active_turn_as_busy() {
        let error = anyhow::Error::from(rpc("thread abc already has an active turn"));
        assert_eq!(normalize(error), HarnessError::ThreadBusy);
    }

    #[test]
    fn recognizes_missing_rollouts_and_invalid_ids() {
        assert!(is_not_found(&rpc(
            "no rollout found for thread id 01a27dc3-ffff-7000-8000-000000000000"
        )));
        assert!(is_not_found(&rpc("thread not found: abc")));
        assert!(is_not_found(&rpc(
            "invalid thread id: invalid character: expected an optional prefix of `urn:uuid:`"
        )));
        assert!(!is_not_found(&rpc("no active turn to steer")));
    }

    #[test]
    fn classifies_transport_and_io_failures() {
        assert_eq!(
            normalize(anyhow::Error::from(rpc("no active turn to interrupt"))),
            HarnessError::Other("no active turn to interrupt".to_owned())
        );
        assert_eq!(
            normalize(anyhow::Error::from(std::io::Error::from(
                ErrorKind::NotFound
            ))),
            HarnessError::NotInstalled
        );
        assert_eq!(
            normalize(anyhow::Error::from(std::io::Error::from(
                ErrorKind::BrokenPipe
            ))),
            HarnessError::Disconnected
        );
        assert_eq!(
            normalize(anyhow::Error::from(HarnessError::ThreadBusy).context("prompt failed")),
            HarnessError::ThreadBusy
        );
    }
}
