//! Codex harness implemented as a thin wrapper over `t2code-harness-acp`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessThread, ModelCatalog, ModelSettings, RunHandle, RunRequest, ThreadMessage,
};
use t2code_harness_acp::AcpHarness;

/// Codex exposed through its Agent Client Protocol (ACP) adapter (`codex-acp`).
#[derive(Clone, Debug)]
pub struct CodexHarness {
    inner: AcpHarness,
}

impl Default for CodexHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexHarness {
    /// Creates a Codex harness invoking `codex-acp` from `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_command("codex-acp", std::iter::empty::<&str>())
    }

    /// Creates a Codex harness using a custom ACP adapter executable and arguments.
    #[must_use]
    pub fn with_command<I, S>(command: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            inner: AcpHarness::new(command)
                .args(args)
                .identity("codex", "Codex"),
        }
    }

    /// Wraps a preconfigured [`AcpHarness`] with the Codex harness identity.
    #[must_use]
    pub fn from_acp(harness: AcpHarness) -> Self {
        Self {
            inner: harness.identity("codex", "Codex"),
        }
    }

    /// Returns the underlying [`AcpHarness`].
    #[must_use]
    pub fn acp(&self) -> &AcpHarness {
        &self.inner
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_codex_acp_with_codex_identity() {
        let harness = CodexHarness::default();
        assert_eq!(harness.id(), "codex");
        assert_eq!(harness.display_name(), "Codex");
        assert_eq!(harness.acp().config().command(), Path::new("codex-acp"));
        assert!(harness.acp().config().arguments().is_empty());
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = CodexHarness::with_command("npx", ["-y", "@agentclientprotocol/codex-acp"]);
        assert_eq!(harness.id(), "codex");
        assert_eq!(harness.display_name(), "Codex");
        assert_eq!(harness.acp().config().command(), Path::new("npx"));
        assert_eq!(
            harness.acp().config().arguments(),
            &["-y", "@agentclientprotocol/codex-acp"]
        );
    }

    #[test]
    fn from_acp_preserves_env_and_applies_codex_identity() {
        let harness = CodexHarness::from_acp(
            AcpHarness::new("/custom/codex-acp")
                .arg("--verbose")
                .env("CODEX_PATH", "/usr/local/bin/codex"),
        );
        assert_eq!(harness.id(), "codex");
        assert_eq!(harness.display_name(), "Codex");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/custom/codex-acp")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("CODEX_PATH")
                .map(String::as_str),
            Some("/usr/local/bin/codex")
        );
    }
}
