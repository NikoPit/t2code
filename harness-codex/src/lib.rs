mod error;
mod native;
mod threads;

use std::path::Path;

use async_trait::async_trait;
use t2code_harness::{Harness, HarnessThread, RunHandle, RunRequest, ThreadMessage};
use t2code_harness_acp::AcpHarness;

/// Codex configured to run through its ACP adapter.
pub struct CodexHarness {
    backend: AcpHarness,
}

impl Default for CodexHarness {
    fn default() -> Self {
        Self::with_command("codex-acp", std::iter::empty::<String>())
    }
}

impl CodexHarness {
    /// Overrides the ACP adapter executable and arguments.
    pub fn with_command(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            backend: AcpHarness::new("codex", "Codex", program, args).with_steering(|response| {
                response.agent_info.as_ref().is_some_and(|info| {
                    info.name == "@agentclientprotocol/codex-acp"
                        && semver::Version::parse(&info.version)
                            .is_ok_and(|version| version >= semver::Version::new(2, 13, 0))
                })
            }),
        }
    }
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> &'static str {
        self.backend.id()
    }

    fn display_name(&self) -> &'static str {
        self.backend.display_name()
    }

    async fn list_threads(&self, working_dir: &Path) -> anyhow::Result<Vec<HarnessThread>> {
        threads::list(working_dir)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn create_thread(&self, working_dir: &Path) -> anyhow::Result<HarnessThread> {
        self.backend.create_thread(working_dir).await
    }

    async fn delete_thread(&self, working_dir: &Path, thread_id: &str) -> anyhow::Result<()> {
        if self.backend.supports_deletion().await? {
            return self.backend.delete_thread(working_dir, thread_id).await;
        }
        self.backend.close_thread(thread_id).await?;
        threads::delete(working_dir, thread_id)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn load_thread(
        &self,
        working_dir: &Path,
        thread_id: &str,
    ) -> anyhow::Result<Vec<ThreadMessage>> {
        self.backend.load_thread(working_dir, thread_id).await
    }

    async fn start(&self, request: RunRequest) -> anyhow::Result<RunHandle> {
        self.backend.start(request).await
    }
}
