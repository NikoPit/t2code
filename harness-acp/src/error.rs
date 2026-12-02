use t2code_harness::HarnessError;

pub(super) fn normalize(error: anyhow::Error) -> HarnessError {
    if let Some(error) = error.downcast_ref::<HarnessError>() {
        error.clone()
    } else if error.is::<tokio::time::error::Elapsed>() {
        HarnessError::Timeout
    } else if error
        .downcast_ref::<agent_client_protocol::Error>()
        .is_some_and(agent_client_protocol::is_connection_terminated)
    {
        HarnessError::Disconnected
    } else {
        HarnessError::Other(format!("{error:#}"))
    }
}
