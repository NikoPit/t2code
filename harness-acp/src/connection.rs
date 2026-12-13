use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
use std::sync::Arc;

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, DynConnectTo, JsonRpcRequest,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            ClientCapabilities, ClientSessionCapabilities, CloseSessionRequest,
            ElicitationCapabilities, ElicitationFormCapabilities, ElicitationUrlCapabilities,
            Implementation, InitializeRequest, InitializeResponse, NoticeCapabilities, SessionId,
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

pub(crate) fn is_command_installed(command: &Path) -> bool {
    let path_var = std::env::var_os("PATH");
    command_exists_in_path(command, path_var.as_deref())
}

pub(crate) fn command_exists_in_path(command: &Path, path_var: Option<&OsStr>) -> bool {
    if command.as_os_str().is_empty() {
        return false;
    }
    if command.components().count() > 1 {
        return is_executable_file(command);
    }
    let Some(path_var) = path_var else {
        return false;
    };
    std::env::split_paths(path_var).any(|dir| is_executable_file(&dir.join(command)))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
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
                .session(ClientSessionCapabilities::new().notices(NoticeCapabilities::new()))
                .elicitation(
                    ElicitationCapabilities::new()
                        .form(ElicitationFormCapabilities::new())
                        .url(ElicitationUrlCapabilities::new()),
                ),
        )
}

pub(crate) async fn send_request_raw<Req: JsonRpcRequest>(
    connection: &ConnectionTo<Agent>,
    request: Req,
    timeout_duration: Duration,
    timeout_context: impl FnOnce() -> String,
) -> Result<std::result::Result<Req::Response, agent_client_protocol::Error>> {
    timeout(
        timeout_duration,
        connection.send_request(request).block_task(),
    )
    .await
    .with_context(timeout_context)
}

pub(crate) async fn send_request<Req: JsonRpcRequest>(
    connection: &ConnectionTo<Agent>,
    request: Req,
    timeout_context: impl FnOnce() -> String,
    error_context: impl FnOnce() -> String,
) -> Result<Req::Response> {
    send_request_raw(connection, request, REQUEST_TIMEOUT, timeout_context)
        .await?
        .with_context(error_context)
}

pub(crate) async fn initialize_connection(
    connection: &ConnectionTo<Agent>,
    display_name: &str,
) -> Result<InitializeResponse> {
    let response = send_request_raw(connection, initialize_request(), STARTUP_TIMEOUT, || {
        format!("{display_name} startup timed out")
    })
    .await?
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

#[cfg(test)]
mod tests {
    use super::*;

    fn create_executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn detects_commands_by_path_and_in_path_env() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-agent");
        create_executable(&bin);

        let non_exec = dir.path().join("plain-file");
        std::fs::write(&non_exec, "not executable").unwrap();

        let sub_dir = dir.path().join("subdir");
        std::fs::create_dir(&sub_dir).unwrap();

        let path_env = std::env::join_paths([dir.path()]).unwrap();

        assert!(command_exists_in_path(&bin, None));
        assert!(!command_exists_in_path(&dir.path().join("missing"), None));
        assert!(!command_exists_in_path(&sub_dir, None));
        assert!(!command_exists_in_path(Path::new(""), Some(&path_env)));

        assert!(command_exists_in_path(
            Path::new("fake-agent"),
            Some(&path_env)
        ));
        assert!(!command_exists_in_path(Path::new("fake-agent"), None));
        assert!(!command_exists_in_path(
            Path::new("missing-agent"),
            Some(&path_env)
        ));

        #[cfg(unix)]
        {
            assert!(!command_exists_in_path(&non_exec, None));
            assert!(!command_exists_in_path(
                Path::new("plain-file"),
                Some(&path_env)
            ));
        }
    }
}
