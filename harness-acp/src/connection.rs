use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
use std::sync::Arc;

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, DynConnectTo,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            ClientCapabilities, ClientSessionCapabilities, CloseSessionRequest, Implementation,
            InitializeRequest, InitializeResponse, NoticeCapabilities, SessionId,
        },
    },
};
use anyhow::{Context, Result, ensure};
use tokio::time::timeout;

pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(test)]
pub(crate) type TestTransportFactory = Arc<dyn Fn() -> DynConnectTo<Client> + Send + Sync>;

pub(crate) fn build_transport(
    config: &AcpAgentConfig,
    #[cfg(test)] test_transport: Option<&TestTransportFactory>,
) -> DynConnectTo<Client> {
    #[cfg(test)]
    if let Some(factory) = test_transport {
        return factory();
    }
    DynConnectTo::new(AcpAgent::new(config.clone()))
}

pub(crate) fn resolve_cwd(working_dir: &Path) -> Result<PathBuf> {
    if working_dir.is_absolute() {
        return Ok(working_dir.to_path_buf());
    }
    Ok(std::env::current_dir()
        .context("could not determine current working directory")?
        .join(working_dir))
}

pub(crate) fn initialize_request() -> InitializeRequest {
    InitializeRequest::new(ProtocolVersion::V1)
        .client_info(Implementation::new("t2code", env!("CARGO_PKG_VERSION")).title("t2code"))
        .client_capabilities(
            ClientCapabilities::new()
                .session(ClientSessionCapabilities::new().notices(NoticeCapabilities::new())),
        )
}

pub(crate) async fn initialize_connection(
    connection: &ConnectionTo<Agent>,
    display_name: &str,
) -> Result<InitializeResponse> {
    let response = timeout(
        STARTUP_TIMEOUT,
        connection.send_request(initialize_request()).block_task(),
    )
    .await
    .with_context(|| format!("{display_name} startup timed out"))?
    .with_context(|| format!("could not initialize {display_name} ACP session"))?;

    ensure!(
        response.protocol_version == ProtocolVersion::V1,
        "{display_name} negotiated unsupported ACP protocol version {:?}",
        response.protocol_version
    );
    Ok(response)
}

pub(crate) async fn close_session_if_supported(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    session_id: SessionId,
) {
    if initialize
        .agent_capabilities
        .session_capabilities
        .close
        .is_some()
    {
        let _ = timeout(
            SHUTDOWN_TIMEOUT,
            connection
                .send_request(CloseSessionRequest::new(session_id))
                .block_task(),
        )
        .await;
    }
}
