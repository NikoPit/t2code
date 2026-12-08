use std::path::Path;

use anyhow::Result;
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessThread, ModelCatalog, ModelSettings, RunHandle, RunRequest, ThreadMessage,
};
use t2code_harness_acp::AcpHarness;

/// Codex exposed through the official ACP adapter.
pub struct CodexHarness {
    inner: AcpHarness,
}

impl Default for CodexHarness {
    fn default() -> Self {
        Self {
            inner: AcpHarness::new("npx")
                .args(["-y", "@agentclientprotocol/codex-acp"])
                .identity("codex", "Codex"),
        }
    }
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> &'static str {
        self.inner.id()
    }

    fn display_name(&self) -> &'static str {
        self.inner.display_name()
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
        self.inner.list_threads(working_dir).await
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        self.inner.list_models(working_dir).await
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread> {
        self.inner.create_thread(working_dir, settings).await
    }

    async fn delete_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()> {
        self.inner.delete_thread(working_dir, thread_id).await
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
        self.inner.load_thread(working_dir, thread_id).await
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        self.inner.start(request).await
    }
}
