//! Finding, starting and stopping the `opencode serve` child process.
//!
//! Every trait operation that needs the HTTP API asks for a [`Server`]. When a server already
//! answers on the configured address it is reused and nothing is spawned; otherwise the harness
//! starts one child for the duration of the operation and stops it again when the [`Server`] is
//! dropped.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use t2code_harness::HarnessError;
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};

use crate::{api::Client, http::Endpoint};

/// Port the OpenCode server listens on unless the harness is configured otherwise.
pub(crate) const DEFAULT_PORT: u16 = 4096;
/// Host the OpenCode server listens on unless the harness is configured otherwise.
pub(crate) const DEFAULT_HOST: &str = "127.0.0.1";
/// Name of the environment variable holding the server password.
pub(crate) const PASSWORD_ENV: &str = "OPENCODE_SERVER_PASSWORD";
/// Name of the environment variable holding the server username.
pub(crate) const USERNAME_ENV: &str = "OPENCODE_SERVER_USERNAME";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const STARTUP_POLL: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Everything needed to reach or start the OpenCode server for one working directory.
#[derive(Clone, Debug)]
pub(crate) struct ServerConfig {
    command: PathBuf,
    args: Vec<String>,
    endpoint: Endpoint,
    env: BTreeMap<String, String>,
}

impl ServerConfig {
    pub(crate) fn new(command: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            command: command.into(),
            args,
            endpoint: Endpoint::new(DEFAULT_HOST, DEFAULT_PORT),
            env: BTreeMap::new(),
        }
    }

    /// Points the harness at an explicit `http://host:port` server address.
    pub(crate) fn with_url(mut self, url: &str) -> Result<Self> {
        let (host, port) = parse_server_url(url)?;
        self.endpoint = Endpoint::new(host, port);
        Ok(self)
    }

    pub(crate) fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        for (name, value) in env {
            self.env.insert(name, value);
        }
        self
    }

    pub(crate) fn command(&self) -> &Path {
        &self.command
    }

    /// The endpoint with the credentials every request to the server must carry.
    pub(crate) fn authorized_endpoint(&self) -> Endpoint {
        let authorization = self.credentials().map(|(username, password)| {
            let encoded = BASE64_STANDARD.encode(format!("{username}:{password}"));
            format!("Basic {encoded}")
        });
        self.endpoint.clone().with_authorization(authorization)
    }

    fn credentials(&self) -> Option<(String, String)> {
        let password = self
            .variable(PASSWORD_ENV)
            .filter(|password| !password.is_empty())?;
        let username = self
            .variable(USERNAME_ENV)
            .filter(|username| !username.is_empty())
            .unwrap_or_else(|| "opencode".to_owned());
        Some((username, password))
    }

    fn variable(&self, name: &str) -> Option<String> {
        self.env
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
    }

    /// The arguments the server child is started with.
    ///
    /// The configured arguments come first so an explicit `with_command` can replace `serve`, and
    /// the network options come last so the harness always controls the address it talks to.
    pub(crate) fn spawn_arguments(&self) -> Vec<String> {
        let mut arguments = self.args.clone();
        arguments.push("--port".to_owned());
        arguments.push(self.endpoint.port().to_string());
        arguments.push("--hostname".to_owned());
        arguments.push(self.endpoint.host().to_owned());
        arguments
    }

    /// Returns a server for `working_dir`, starting one when nothing answers yet.
    pub(crate) async fn connect(&self, working_dir: &Path) -> Result<Server> {
        let endpoint = self.authorized_endpoint();
        if probe(&endpoint).await {
            return Ok(Server {
                endpoint,
                _child: None,
            });
        }

        let mut child = self.spawn(working_dir).await?;
        if let Err(error) = self.wait_until_ready(&mut child, &endpoint).await {
            let _ = child.start_kill();
            return Err(error);
        }
        Ok(Server {
            endpoint,
            _child: Some(child),
        })
    }

    async fn spawn(&self, working_dir: &Path) -> Result<Child> {
        let mut command = Command::new(&self.command);
        command
            .args(self.spawn_arguments())
            .current_dir(working_dir)
            .envs(&self.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.spawn().map_err(|error| {
            anyhow::Error::from(HarnessError::NotInstalled)
                .context("could not start the OpenCode server")
                .context(error)
        })
    }

    async fn wait_until_ready(&self, child: &mut Child, endpoint: &Endpoint) -> Result<()> {
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = child
                .try_wait()
                .context("could not observe the server child")?
            {
                let stderr = read_stderr(child).await;
                bail!(
                    "the OpenCode server exited with {status} before it answered on {}{}",
                    endpoint.url(),
                    if stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr}")
                    }
                );
            }
            if probe(endpoint).await {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "the OpenCode server did not answer on {} within {} seconds",
                    endpoint.url(),
                    STARTUP_TIMEOUT.as_secs()
                );
            }
            sleep(STARTUP_POLL).await;
        }
    }
}

/// A reachable server, owning the child process when the harness started it.
///
/// The child is started with `kill_on_drop`, so dropping the server stops it.
pub(crate) struct Server {
    endpoint: Endpoint,
    _child: Option<Child>,
}

impl Server {
    pub(crate) fn client(&self, working_dir: &Path) -> Client {
        Client::new(self.endpoint.clone(), working_dir.to_path_buf())
    }
}

async fn probe(endpoint: &Endpoint) -> bool {
    let request = endpoint.request("GET", "/global/health", None);
    match timeout(PROBE_TIMEOUT, request).await {
        Ok(Ok(response)) => response.is_success(),
        Ok(Err(_)) | Err(_) => false,
    }
}

async fn read_stderr(child: &mut Child) -> String {
    let Some(mut stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buffer = Vec::new();
    let _ = timeout(
        STDERR_READ_TIMEOUT,
        tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut buffer),
    )
    .await;
    String::from_utf8_lossy(&buffer).trim().to_owned()
}

/// Parses `http://host:port`, `host:port` or a bare host.
pub(crate) fn parse_server_url(url: &str) -> Result<(String, u16)> {
    let trimmed = url.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    if without_scheme.is_empty() {
        bail!("'{url}' is not a server address");
    }
    match without_scheme.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            let port = port
                .parse::<u16>()
                .with_context(|| format!("'{url}' does not contain a valid port"))?;
            Ok((host.to_owned(), port))
        }
        Some(_) => Err(anyhow!("'{url}' does not contain a host")),
        None => Ok((without_scheme.to_owned(), DEFAULT_PORT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_network_options_after_the_configured_arguments() {
        let config = ServerConfig::new("opencode", vec!["serve".to_owned()])
            .with_url("http://127.0.0.1:5000")
            .unwrap();
        assert_eq!(
            config.spawn_arguments(),
            ["serve", "--port", "5000", "--hostname", "127.0.0.1"]
        );
        assert_eq!(config.command(), Path::new("opencode"));
    }

    #[test]
    fn parses_server_addresses_with_or_without_a_scheme_and_port() {
        assert_eq!(
            parse_server_url("http://127.0.0.1:4096").unwrap(),
            ("127.0.0.1".to_owned(), 4096)
        );
        assert_eq!(
            parse_server_url("localhost:1234/").unwrap(),
            ("localhost".to_owned(), 1234)
        );
        assert_eq!(
            parse_server_url("localhost").unwrap(),
            ("localhost".to_owned(), DEFAULT_PORT)
        );
        assert!(parse_server_url("http://:4096").is_err());
        assert!(parse_server_url("http://host:port").is_err());
    }

    #[test]
    fn builds_basic_authorization_from_configured_credentials() {
        let config = ServerConfig::new("opencode", Vec::new()).with_env(BTreeMap::from([
            (PASSWORD_ENV.to_owned(), "secret".to_owned()),
            (USERNAME_ENV.to_owned(), "tester".to_owned()),
        ]));
        let endpoint = config.authorized_endpoint();
        assert_eq!(endpoint.url(), "http://127.0.0.1:4096");
        // "tester:secret"
        assert_eq!(endpoint.authorization(), Some("Basic dGVzdGVyOnNlY3JldA=="));
        assert_eq!(
            config.credentials(),
            Some(("tester".to_owned(), "secret".to_owned()))
        );

        let anonymous = ServerConfig::new("opencode", Vec::new())
            .with_env(BTreeMap::from([(PASSWORD_ENV.to_owned(), String::new())]));
        assert_eq!(anonymous.credentials(), None);
    }
}
