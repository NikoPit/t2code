//! Antigravity harness implemented as a thin wrapper over `t2code-harness-acp`.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use anyhow::Result;
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessThread, ModelCatalog, ModelSettings, RunHandle, RunRequest, ThreadMessage,
};
use t2code_harness_acp::AcpHarness;

const DEFAULT_APP_DATA_DIR: &str = "antigravity-cli";
const FALLBACK_APP_DATA_DIRS: &[&str] = &["antigravity", "antigravity-ide"];

/// Antigravity exposed through its Agent Client Protocol (ACP) adapter (`agy acp`).
#[derive(Clone, Debug)]
pub struct AntigravityHarness {
    inner: AcpHarness,
    #[cfg(test)]
    gemini_dir_override: Option<PathBuf>,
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
            #[cfg(test)]
            gemini_dir_override: None,
        }
    }

    /// Wraps a preconfigured [`AcpHarness`] with the Antigravity harness identity.
    #[must_use]
    pub fn from_acp(harness: AcpHarness) -> Self {
        Self {
            inner: harness.identity("antigravity", "Antigravity"),
            #[cfg(test)]
            gemini_dir_override: None,
        }
    }

    /// Returns the underlying [`AcpHarness`].
    #[must_use]
    pub fn acp(&self) -> &AcpHarness {
        &self.inner
    }

    #[cfg(test)]
    fn with_gemini_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.gemini_dir_override = Some(dir.into());
        self
    }

    /// Resolves the ACP harness instance for an existing `thread_id`.
    ///
    /// `agy acp` defaults to `--app-data-dir antigravity-cli`, yet `session/list` also surfaces
    /// conversations from fallback Antigravity stores (such as `~/.gemini/antigravity`). Loading
    /// or prompting those sessions without pointing `agy acp` at their owning `--app-data-dir`
    /// produces empty history replays and trajectory-not-found errors.
    fn harness_for_thread(&self, thread_id: &str) -> Cow<'_, AcpHarness> {
        let Some(app_data_dir) = self.fallback_app_data_dir_for_thread(thread_id) else {
            return Cow::Borrowed(&self.inner);
        };
        Cow::Owned(self.inner.clone().args(["--app-data-dir", app_data_dir]))
    }

    fn fallback_app_data_dir_for_thread(&self, thread_id: &str) -> Option<&'static str> {
        if !is_safe_session_id(thread_id) {
            return None;
        }
        let args = self.inner.config().arguments();
        if has_app_data_dir_arg(args) {
            return None;
        }
        let gemini_dir = self.resolve_gemini_dir(args)?;
        if conversation_exists(&gemini_dir.join(DEFAULT_APP_DATA_DIR), thread_id) {
            return None;
        }
        FALLBACK_APP_DATA_DIRS
            .iter()
            .copied()
            .find(|dir| conversation_exists(&gemini_dir.join(dir), thread_id))
    }

    fn resolve_gemini_dir(&self, args: &[String]) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(dir) = &self.gemini_dir_override {
            return Some(dir.clone());
        }
        if let Some(dir) = explicit_gemini_dir(args)
            && dir.is_absolute()
        {
            return Some(dir);
        }
        default_gemini_dir()
    }
}

fn is_safe_session_id(thread_id: &str) -> bool {
    !thread_id.is_empty()
        && !thread_id.contains('/')
        && !thread_id.contains('\\')
        && !thread_id.contains('\0')
        && !thread_id.contains("..")
}

fn has_app_data_dir_arg(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(arg.as_str(), "--app-data-dir" | "--app_data_dir")
            || arg.starts_with("--app-data-dir=")
            || arg.starts_with("--app_data_dir=")
    })
}

fn explicit_gemini_dir(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg
            .strip_prefix("--gemini-dir=")
            .or_else(|| arg.strip_prefix("--gemini_dir="))
        {
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        } else if matches!(arg.as_str(), "--gemini-dir" | "--gemini_dir")
            && let Some(value) = iter.next()
            && !value.is_empty()
        {
            return Some(PathBuf::from(value));
        }
    }
    None
}

fn default_gemini_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".gemini"))
}

fn conversation_exists(app_data_dir: &Path, thread_id: &str) -> bool {
    let conversations_dir = app_data_dir.join("conversations");
    ["db", "pb"].into_iter().any(|ext| {
        conversations_dir
            .join(format!("{thread_id}.{ext}"))
            .is_file()
    })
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
        self.harness_for_thread(thread_id)
            .delete_thread(working_dir, thread_id)
            .await
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
        self.harness_for_thread(thread_id)
            .load_thread(working_dir, thread_id)
            .await
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        self.harness_for_thread(&request.thread_id)
            .start(request)
            .await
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

    #[test]
    fn routes_fallback_store_sessions_to_owning_app_data_dir() {
        let gemini_dir = tempfile::tempdir().unwrap();
        let cli_dir = gemini_dir.path().join("antigravity-cli/conversations");
        let desktop_dir = gemini_dir.path().join("antigravity/conversations");
        let ide_dir = gemini_dir.path().join("antigravity-ide/conversations");
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::create_dir_all(&desktop_dir).unwrap();
        std::fs::create_dir_all(&ide_dir).unwrap();

        std::fs::write(cli_dir.join("cli-session.db"), b"").unwrap();
        std::fs::write(desktop_dir.join("desktop-db.db"), b"").unwrap();
        std::fs::write(desktop_dir.join("desktop-pb.pb"), b"").unwrap();
        std::fs::write(ide_dir.join("ide-session.db"), b"").unwrap();

        let harness = AntigravityHarness::new().with_gemini_dir(gemini_dir.path());

        assert_eq!(
            harness
                .harness_for_thread("cli-session")
                .config()
                .arguments(),
            &["acp"]
        );
        assert_eq!(
            harness
                .harness_for_thread("desktop-db")
                .config()
                .arguments(),
            &["acp", "--app-data-dir", "antigravity"]
        );
        assert_eq!(
            harness
                .harness_for_thread("desktop-pb")
                .config()
                .arguments(),
            &["acp", "--app-data-dir", "antigravity"]
        );
        assert_eq!(
            harness
                .harness_for_thread("ide-session")
                .config()
                .arguments(),
            &["acp", "--app-data-dir", "antigravity-ide"]
        );
        assert_eq!(
            harness
                .harness_for_thread("unknown-session")
                .config()
                .arguments(),
            &["acp"]
        );
    }

    #[test]
    fn prefers_default_cli_store_when_session_exists_in_both() {
        let gemini_dir = tempfile::tempdir().unwrap();
        let cli_dir = gemini_dir.path().join("antigravity-cli/conversations");
        let desktop_dir = gemini_dir.path().join("antigravity/conversations");
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::create_dir_all(&desktop_dir).unwrap();

        std::fs::write(cli_dir.join("shared-id.db"), b"").unwrap();
        std::fs::write(desktop_dir.join("shared-id.db"), b"").unwrap();

        let harness = AntigravityHarness::new().with_gemini_dir(gemini_dir.path());
        assert_eq!(
            harness.harness_for_thread("shared-id").config().arguments(),
            &["acp"]
        );
    }

    #[test]
    fn respects_explicit_app_data_dir_and_gemini_dir_flags() {
        let gemini_dir = tempfile::tempdir().unwrap();
        let desktop_dir = gemini_dir.path().join("antigravity/conversations");
        std::fs::create_dir_all(&desktop_dir).unwrap();
        std::fs::write(desktop_dir.join("desktop-session.db"), b"").unwrap();

        let explicit_app_dir =
            AntigravityHarness::with_command("agy", ["acp", "--app-data-dir", "custom-store"])
                .with_gemini_dir(gemini_dir.path());
        assert_eq!(
            explicit_app_dir
                .harness_for_thread("desktop-session")
                .config()
                .arguments(),
            &["acp", "--app-data-dir", "custom-store"]
        );

        let explicit_app_dir_eq =
            AntigravityHarness::with_command("agy", ["acp", "--app_data_dir=custom-store"])
                .with_gemini_dir(gemini_dir.path());
        assert_eq!(
            explicit_app_dir_eq
                .harness_for_thread("desktop-session")
                .config()
                .arguments(),
            &["acp", "--app_data_dir=custom-store"]
        );

        let gemini_dir_arg = gemini_dir.path().to_string_lossy().into_owned();
        let explicit_gemini = AntigravityHarness::with_command(
            "agy",
            ["acp", "--gemini-dir", gemini_dir_arg.as_str()],
        );
        assert_eq!(
            explicit_gemini
                .harness_for_thread("desktop-session")
                .config()
                .arguments(),
            &[
                "acp",
                "--gemini-dir",
                gemini_dir_arg.as_str(),
                "--app-data-dir",
                "antigravity"
            ]
        );
    }

    #[test]
    fn ignores_empty_or_path_like_session_ids() {
        let gemini_dir = tempfile::tempdir().unwrap();
        let harness = AntigravityHarness::new().with_gemini_dir(gemini_dir.path());

        for bad_id in ["", "../escape", "a/b", "a\\b", "bad\0id"] {
            assert_eq!(
                harness.harness_for_thread(bad_id).config().arguments(),
                &["acp"]
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires agy CLI and local Antigravity sessions; read-only live verification"]
    async fn live_loads_existing_antigravity_session_history() {
        let harness = AntigravityHarness::default();
        let cwd = std::env::current_dir().unwrap();
        let threads = harness.list_threads(&cwd).await.unwrap();
        assert!(
            !threads.is_empty(),
            "expected at least one existing Antigravity session"
        );
        let first = &threads[0];
        let messages = harness.load_thread(&cwd, &first.id).await.unwrap();
        assert!(
            !messages.is_empty(),
            "expected non-empty replayed history for session {}",
            first.id
        );
    }
}
