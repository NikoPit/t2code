//! OpenCode harness driven by the local HTTP API that `opencode serve` exposes.
//!
//! The harness talks to a loopback server carrying a working directory per request, and follows a
//! turn through the server's server-sent event stream. The ACP adapter (`opencode acp`) is still
//! available through [`OpenCodeAcpHarness`], but it is no longer the default backend.

mod api;
mod http;
mod models;
mod protocol;
mod server;
mod session;
mod threads;
mod translate;

#[cfg(test)]
mod mock;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use t2code_harness::{
    FollowUpSupport, Harness, HarnessCapabilities, HarnessThread, LoadedThread, ModelCatalog,
    ModelSettings, SessionHandle,
};

use crate::{
    protocol::ModelRef, server::ServerConfig, session::SessionConfig, threads as thread_mapping,
};

/// Identifier the harness registers under.
pub(crate) const HARNESS_ID: &str = "opencode";

/// OpenCode exposed through its native HTTP API.
///
/// Every operation talks to a server on the configured address; when nothing answers there, the
/// harness starts `opencode serve` for the duration of the operation.
#[derive(Clone, Debug)]
pub struct OpenCodeHarness {
    server: ServerConfig,
}

impl Default for OpenCodeHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeHarness {
    /// Creates a harness that starts `opencode serve` from `PATH` when no server answers.
    #[must_use]
    pub fn new() -> Self {
        Self::with_command("opencode", ["serve"])
    }

    /// Creates a harness that runs `command` with `args` to start the server.
    ///
    /// The harness appends `--port` and `--hostname` to `args`, so the address it talks to is
    /// always the address the server listens on.
    #[must_use]
    pub fn with_command<I, S>(command: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            server: ServerConfig::new(command, args.into_iter().map(Into::into).collect()),
        }
    }

    /// Points the harness at an already-running server, for example `http://127.0.0.1:4096`.
    pub fn with_server_url(mut self, url: &str) -> Result<Self> {
        self.server = self.server.with_url(url)?;
        Ok(self)
    }

    /// Sets an environment variable for the server child.
    ///
    /// `OPENCODE_SERVER_PASSWORD` and `OPENCODE_SERVER_USERNAME` also become the credentials of
    /// every request the harness sends.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let mut env = std::collections::BTreeMap::new();
        env.insert(name.into(), value.into());
        self.server = self.server.with_env(env);
        self
    }
}

#[async_trait]
impl Harness for OpenCodeHarness {
    fn id(&self) -> &'static str {
        HARNESS_ID
    }

    fn display_name(&self) -> &'static str {
        "OpenCode"
    }

    fn is_installed(&self) -> bool {
        which::which(self.server.command()).is_ok()
    }

    /// OpenCode can list, archive and fork sessions, and it accepts a message while a turn is
    /// running by writing it to the session for the running turn to pick up. It has no way to
    /// inject a message into the request already in flight, so follow-ups are queued, not steered.
    async fn capabilities(&self, _working_dir: &Path) -> Result<HarnessCapabilities> {
        Ok(HarnessCapabilities {
            list_threads: true,
            archive_thread: true,
            fork_thread: true,
            follow_up: FollowUpSupport::Queue,
        })
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
        let server = self.server.connect(working_dir).await?;
        let client = server.client(working_dir);
        let sessions = client.list_sessions().await?;
        // Display names are a nicety: thread listing still works when the catalog is unavailable.
        let names = models::display_names(&client.providers().await.unwrap_or_default());

        let mut threads = sessions
            .iter()
            .filter(|session| thread_mapping::is_listable(session))
            .map(|session| thread_mapping::thread(session, &names))
            .collect::<Vec<_>>();
        threads.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at));
        Ok(threads)
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        let server = self.server.connect(working_dir).await?;
        let client = server.client(working_dir);
        let providers = client.providers().await?;
        Ok(models::catalog(&providers))
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread> {
        let server = self.server.connect(working_dir).await?;
        let client = server.client(working_dir);
        let model = settings.model.as_deref().and_then(ModelRef::parse);
        let variant = settings
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|variant| !variant.is_empty());
        let session = client.create_session(None, model.as_ref(), variant).await?;
        let names = models::display_names(&client.providers().await.unwrap_or_default());
        Ok(thread_mapping::thread(&session, &names))
    }

    async fn archive_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()> {
        let server = self.server.connect(working_dir).await?;
        let client = server.client(working_dir);
        client
            .archive_session(thread_id, current_time_millis())
            .await
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<LoadedThread> {
        let server = self.server.connect(working_dir).await?;
        let client = server.client(working_dir);
        let session = client.session(thread_id).await?;
        let messages = client.messages(thread_id).await?;
        Ok(thread_mapping::loaded_thread(Some(&session), messages))
    }

    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle> {
        session::open(
            &SessionConfig {
                server: self.server.clone(),
                display_name: self.display_name(),
            },
            working_dir,
            thread_id,
        )
        .await
    }
}

fn current_time_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

t2code_harness_acp::define_acp_harness! {
    /// OpenCode exposed through its Agent Client Protocol adapter (`opencode acp`).
    ///
    /// This backend is kept for comparison with [`OpenCodeHarness`] and is not registered by
    /// default.
    pub struct OpenCodeAcpHarness {
        id: "opencode",
        display_name: "OpenCode",
        default_command: "opencode",
        default_args: ["acp"],
    }
}
