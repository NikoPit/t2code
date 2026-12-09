use std::io::ErrorKind;

use agent_client_protocol::{ErrorCode, is_connection_terminated, is_incoming_transport_closed};
use t2code_harness::HarnessError;

/// Returns whether an ACP error indicates a missing session or resource.
pub(crate) fn is_not_found(error: &agent_client_protocol::Error) -> bool {
    error.code == ErrorCode::RESOURCE_NOT_FOUND
}

/// Classifies ACP and transport errors into backend-independent harness errors.
pub(crate) fn normalize(error: anyhow::Error) -> HarnessError {
    if let Some(harness_error) = error.downcast_ref::<HarnessError>() {
        return harness_error.clone();
    }
    if error.is::<tokio::time::error::Elapsed>() {
        return HarnessError::Timeout;
    }
    if let Some(acp_error) = error.downcast_ref::<agent_client_protocol::Error>()
        && (is_connection_terminated(acp_error) || is_incoming_transport_closed(acp_error))
    {
        return HarnessError::Disconnected;
    }
    if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
        if io_error.kind() == ErrorKind::TimedOut {
            return HarnessError::Timeout;
        }
        if matches!(
            io_error.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
        ) {
            return HarnessError::Disconnected;
        }
    }
    HarnessError::Other(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_harness_errors_and_classifies_io_failures() {
        let busy = anyhow::Error::from(HarnessError::ThreadBusy).context("start failed");
        assert_eq!(normalize(busy), HarnessError::ThreadBusy);

        let broken_pipe =
            anyhow::Error::from(std::io::Error::from(ErrorKind::BrokenPipe)).context("write");
        assert_eq!(normalize(broken_pipe), HarnessError::Disconnected);

        let io_timeout =
            anyhow::Error::from(std::io::Error::from(ErrorKind::TimedOut)).context("read");
        assert_eq!(normalize(io_timeout), HarnessError::Timeout);

        let permission_denied =
            anyhow::Error::from(std::io::Error::from(ErrorKind::PermissionDenied));
        let expected = format!("{permission_denied:#}");
        assert_eq!(normalize(permission_denied), HarnessError::Other(expected));
    }

    #[tokio::test]
    async fn classifies_tokio_timeouts() {
        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(
            normalize(anyhow::Error::from(elapsed).context("ACP request timed out")),
            HarnessError::Timeout
        );
    }

    #[test]
    fn identifies_resource_not_found_errors() {
        let not_found = agent_client_protocol::Error::new(ErrorCode::RESOURCE_NOT_FOUND, "missing");
        assert!(is_not_found(&not_found));
        assert!(!is_not_found(
            &agent_client_protocol::Error::invalid_params()
        ));
    }
}
