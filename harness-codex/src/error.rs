use std::io::ErrorKind;

use t2code_harness::HarnessError;

/// Classify errors before their structured information is lost to formatting.
pub(super) fn normalize(error: anyhow::Error) -> HarnessError {
    if let Some(error) = error.downcast_ref::<HarnessError>() {
        return error.clone();
    }
    if error.is::<tokio::time::error::Elapsed>() {
        return HarnessError::Timeout;
    }
    match error.downcast_ref::<codex_codes::Error>() {
        Some(codex_codes::Error::JsonRpc {
            code: -32600,
            message,
            ..
        }) if message.starts_with("thread ") && message.contains(" already has an active turn") => {
            HarnessError::ThreadBusy
        }
        Some(codex_codes::Error::JsonRpc {
            code: -32600,
            message,
            ..
        }) if message.starts_with("thread ")
            && message.ends_with(" already has an active writer") =>
        {
            HarnessError::ThreadInUse
        }
        Some(codex_codes::Error::ConnectionClosed | codex_codes::Error::ServerClosed) => {
            HarnessError::Disconnected
        }
        Some(codex_codes::Error::Io(error)) if error.kind() == ErrorKind::TimedOut => {
            HarnessError::Timeout
        }
        Some(codex_codes::Error::Io(error))
            if matches!(
                error.kind(),
                ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset
                    | ErrorKind::NotConnected
                    | ErrorKind::UnexpectedEof
            ) =>
        {
            HarnessError::Disconnected
        }
        _ => HarnessError::Other(format!("{error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc_error(code: i64, message: &str) -> anyhow::Error {
        codex_codes::Error::JsonRpc {
            code,
            message: message.to_owned(),
            data: None,
        }
        .into()
    }

    #[test]
    fn recognizes_a_busy_thread_through_error_context() {
        let error = rpc_error(
            -32600,
            "thread 01a22b3e-5c02-79e1-a499-67fc99047ebd already has an active turn",
        )
        .context("could not start Codex turn");

        let error = normalize(error);
        assert_eq!(error, HarnessError::ThreadBusy);
        assert_eq!(
            error.to_string(),
            "This conversation already has a run in progress."
        );
    }

    #[test]
    fn recognizes_a_thread_with_an_active_writer() {
        let error = rpc_error(
            -32600,
            "thread 01a22b46-b70b-7f20-a3af-36e7ae2e20b3 already has an active writer",
        );

        let error = normalize(error);
        assert_eq!(error, HarnessError::ThreadInUse);
        assert_eq!(
            error.to_string(),
            "This conversation is already open in another session."
        );
    }

    #[test]
    fn preserves_unrecognized_rpc_errors_and_their_context() {
        for (code, message) in [
            (-32600, "no rollout found for thread id missing"),
            (-32600, "invalid thread ID"),
            (-32601, "thread example already has an active turn"),
            (-32601, "thread example already has an active writer"),
        ] {
            let error = rpc_error(code, message).context("could not resume Codex thread");
            let details = format!("{error:#}");
            assert_eq!(normalize(error), HarnessError::Other(details));
        }
    }

    #[test]
    fn recognizes_connection_failures_without_hiding_other_io_errors() {
        for error in [
            codex_codes::Error::ConnectionClosed,
            codex_codes::Error::ServerClosed,
            codex_codes::Error::Io(std::io::Error::from(ErrorKind::BrokenPipe)),
        ] {
            assert_eq!(
                normalize(anyhow::Error::from(error).context("could not read Codex response")),
                HarnessError::Disconnected
            );
        }

        let error = anyhow::Error::from(codex_codes::Error::Io(std::io::Error::from(
            ErrorKind::PermissionDenied,
        )));
        let details = format!("{error:#}");
        assert_eq!(normalize(error), HarnessError::Other(details));
    }

    #[tokio::test]
    async fn recognizes_timeouts_through_error_context() {
        let error = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(
            normalize(anyhow::Error::from(error).context("Codex thread resume timed out")),
            HarnessError::Timeout
        );
        assert_eq!(
            normalize(codex_codes::Error::Io(std::io::Error::from(ErrorKind::TimedOut)).into()),
            HarnessError::Timeout
        );
    }
}
