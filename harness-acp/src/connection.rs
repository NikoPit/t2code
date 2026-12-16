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
            CompactionCapabilities, ElicitationCapabilities, ElicitationFormCapabilities,
            ElicitationUrlCapabilities, Implementation, InitializeRequest, InitializeResponse,
            Meta, NoticeCapabilities, SessionId,
        },
    },
};
use anyhow::{Context, Result, ensure};
use t2code_harness::AdapterVersion;
use tokio::{process::Command, time::timeout};

pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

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
    which::which_in(command, path_var, Path::new(".")).is_ok()
}

pub(crate) fn resolve_cwd(working_dir: &Path) -> Result<PathBuf> {
    if working_dir.is_absolute() {
        return Ok(working_dir.to_path_buf());
    }
    Ok(std::env::current_dir()
        .context("could not determine current working directory")?
        .join(working_dir))
}

/// Asks the configured adapter for its version, returning `None` when it cannot be determined.
pub(crate) async fn probe_adapter_version(config: &AcpAgentConfig) -> Option<AdapterVersion> {
    probe_adapter_version_within(config, VERSION_PROBE_TIMEOUT).await
}

async fn probe_adapter_version_within(
    config: &AcpAgentConfig,
    limit: Duration,
) -> Option<AdapterVersion> {
    let mut command = Command::new(config.command());
    command
        .args(config.arguments())
        .arg("--version")
        .envs(config.environment())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = timeout(limit, command.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    AdapterVersion::parse(&stdout).or_else(|| AdapterVersion::parse(&stderr))
}

pub(crate) fn initialize_request(client_meta: Option<Meta>) -> InitializeRequest {
    InitializeRequest::new(ProtocolVersion::V1)
        .client_info(Implementation::new("t2code", env!("CARGO_PKG_VERSION")).title("t2code"))
        .client_capabilities(
            ClientCapabilities::new()
                .session(
                    ClientSessionCapabilities::new()
                        .notices(NoticeCapabilities::new())
                        .compaction(CompactionCapabilities::new()),
                )
                .elicitation(
                    ElicitationCapabilities::new()
                        .form(ElicitationFormCapabilities::new())
                        .url(ElicitationUrlCapabilities::new()),
                )
                .meta(client_meta),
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
    client_meta: Option<Meta>,
) -> Result<InitializeResponse> {
    let response = send_request_raw(
        connection,
        initialize_request(client_meta),
        STARTUP_TIMEOUT,
        || format!("{display_name} startup timed out"),
    )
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
        create_script(path, "#!/bin/sh\n");
    }

    fn create_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[cfg(unix)]
    fn script_config(body: &str) -> (tempfile::TempDir, AcpAgentConfig) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-adapter");
        create_script(&bin, body);
        let config = AcpAgentConfig::new(bin);
        (dir, config)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probes_adapter_version_from_stdout_and_stderr() {
        let (_dir, config) = script_config("#!/bin/sh\necho 'fake-adapter 1.4.2'\n");
        assert_eq!(
            probe_adapter_version(&config).await,
            Some(AdapterVersion::new(1, 4, 2))
        );

        let (_dir, config) = script_config("#!/bin/sh\necho 'fake-adapter 0.13.0-rc.1' >&2\n");
        assert_eq!(
            probe_adapter_version(&config).await,
            Some(AdapterVersion::new(0, 13, 0))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_reports_unknown_for_failing_or_unparsable_output() {
        let (_dir, config) = script_config("#!/bin/sh\necho '1.2.3'\nexit 2\n");
        assert_eq!(probe_adapter_version(&config).await, None);

        let (_dir, config) = script_config("#!/bin/sh\necho 'no version here'\n");
        assert_eq!(probe_adapter_version(&config).await, None);

        let (dir, _config) = script_config("#!/bin/sh\necho '1.2.3'\n");
        let missing = AcpAgentConfig::new(dir.path().join("missing-adapter"));
        assert_eq!(probe_adapter_version(&missing).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_gives_up_on_a_hanging_adapter() {
        let (_dir, config) = script_config("#!/bin/sh\nsleep 30\n");
        let started = std::time::Instant::now();
        assert_eq!(
            probe_adapter_version_within(&config, Duration::from_millis(200)).await,
            None
        );
        assert!(started.elapsed() < VERSION_PROBE_TIMEOUT);
    }

    #[test]
    fn detects_commands_by_path_and_in_path_env() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir
            .path()
            .join(format!("fake-agent{}", std::env::consts::EXE_SUFFIX));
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
