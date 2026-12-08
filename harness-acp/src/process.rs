use std::{future::Future, path::PathBuf, str::FromStr};

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client,
    schema::ProtocolVersion,
    v1::ConnectionTo,
    v1::schema::{InitializeRequest, InitializeResponse},
};

/// Configuration for launching an ACP agent process.
#[derive(Clone, Debug)]
pub struct AcpHarness {
    pub(super) id: &'static str,
    pub(super) display_name: &'static str,
    command: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

impl AcpHarness {
    /// Creates an ACP harness that launches `command`.
    pub fn new(command: impl Into<PathBuf>) -> Self {
        Self {
            id: "acp",
            display_name: "ACP agent",
            command: command.into(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    /// Sets the identity exposed through the application harness trait.
    pub fn identity(mut self, id: &'static str, display_name: &'static str) -> Self {
        self.id = id;
        self.display_name = display_name;
        self
    }

    /// Appends arguments passed to the ACP agent process.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends arguments passed to the ACP agent process.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Appends environment variables passed to the ACP agent process.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Builds an ACP SDK process transport for this agent.
    pub fn agent(&self) -> anyhow::Result<AcpAgent> {
        let mut config = AcpAgentConfig::new(self.command.clone()).args(self.args.clone());
        for (key, value) in &self.env {
            config = config.env(key.clone(), value.clone());
        }
        Ok(AcpAgent::new(config))
    }

    /// Opens an ACP connection and runs `operation` with its typed v1 client.
    pub async fn with_connection<T, F, Fut>(&self, operation: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(ConnectionTo<Agent>, InitializeResponse) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        Client
            .v1()
            .connect_with(
                self.agent()?,
                |connection: ConnectionTo<Agent>| async move {
                    let initialized = connection
                        .send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    operation(connection, initialized).await.map_err(|error| {
                        agent_client_protocol::Error::internal_error().data(error.to_string())
                    })
                },
            )
            .await
            .map_err(Into::into)
    }

    /// Parses a shell-style command and arguments into an ACP harness.
    pub fn from_command(command: &str) -> anyhow::Result<Self> {
        let agent = AcpAgent::from_str(command)?;
        let config = agent.into_config();
        Ok(Self {
            id: "acp",
            display_name: "ACP agent",
            command: config.command().to_path_buf(),
            args: config.arguments().to_vec(),
            env: config
                .environment()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        })
    }
}
