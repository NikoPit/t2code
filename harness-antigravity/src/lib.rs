//! Antigravity harness implemented as a thin wrapper over `t2code-harness-acp`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessThread, ModelCatalog, ModelSettings, RunHandle, RunRequest, ThreadMessage,
};
use t2code_harness_acp::AcpHarness;

/// Antigravity exposed through its Agent Client Protocol (ACP) adapter (`agy acp`).
#[derive(Clone, Debug)]
pub struct AntigravityHarness {
    inner: AcpHarness,
}

impl Default for AntigravityHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl AntigravityHarness {
    /// Creates an Antigravity harness invoking `agy acp` from `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_command("agy", ["acp"])
    }

    /// Creates an Antigravity harness using a custom ACP adapter executable and arguments.
    #[must_use]
    pub fn with_command<I, S>(command: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            inner: AcpHarness::new(command)
                .args(args)
                .identity("antigravity", "Antigravity"),
        }
    }

    /// Wraps a preconfigured [`AcpHarness`] with the Antigravity harness identity.
    #[must_use]
    pub fn from_acp(harness: AcpHarness) -> Self {
        Self {
            inner: harness.identity("antigravity", "Antigravity"),
        }
    }

    /// Returns the underlying [`AcpHarness`].
    #[must_use]
    pub fn acp(&self) -> &AcpHarness {
        &self.inner
    }
}

#[async_trait]
impl Harness for AntigravityHarness {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_agy_acp_with_antigravity_identity() {
        let harness = AntigravityHarness::default();
        assert_eq!(harness.id(), "antigravity");
        assert_eq!(harness.display_name(), "Antigravity");
        assert_eq!(harness.acp().config().command(), Path::new("agy"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = AntigravityHarness::with_command(
            "/Applications/Gemini.app/Contents/Helpers/agy",
            ["acp", "--sandbox"],
        );
        assert_eq!(harness.id(), "antigravity");
        assert_eq!(harness.display_name(), "Antigravity");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/Applications/Gemini.app/Contents/Helpers/agy")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--sandbox"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_antigravity_identity() {
        let harness = AntigravityHarness::from_acp(
            AcpHarness::new("/custom/agy")
                .arg("acp")
                .env("GEMINI_API_KEY", "test-key"),
        );
        assert_eq!(harness.id(), "antigravity");
        assert_eq!(harness.display_name(), "Antigravity");
        assert_eq!(harness.acp().config().command(), Path::new("/custom/agy"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("GEMINI_API_KEY")
                .map(String::as_str),
            Some("test-key")
        );
    }
}
