//! Antigravity harness over `t2code-harness-acp` with local session deletion fallback.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessThread, ModelCatalog, ModelSettings, RunHandle, RunRequest, ThreadMessage,
};
use t2code_harness_acp::{AcpHarness, DeleteSessionOutcome};

const DEFAULT_GEMINI_DIR: &str = ".gemini";
const DEFAULT_APP_DATA_DIR: &str = "antigravity-cli";
const FALLBACK_APP_DATA_DIRS: &[&str] = &["antigravity", "antigravity-ide"];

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
    /// Creates a harness using the default `agy acp` command from `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_command("agy", ["acp"])
    }

    /// Creates a harness using a custom ACP adapter executable and arguments.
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

    /// Wraps a preconfigured [`AcpHarness`] with Antigravity identity.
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

    async fn delete_local_session(&self, thread_id: &str) -> Result<()> {
        if !is_safe_session_id(thread_id) {
            bail!("invalid Antigravity session id: {thread_id}");
        }
        let app_data_dirs = resolve_app_data_dirs(
            self.inner.config().arguments(),
            self.inner.config().environment(),
        )
        .context("could not locate Antigravity data directory")?;
        let thread_id = thread_id.to_owned();
        tokio::task::spawn_blocking(move || remove_local_session_files(&app_data_dirs, &thread_id))
            .await
            .context("Antigravity session deletion task failed")?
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

    fn is_installed(&self) -> bool {
        self.inner.is_installed()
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

    async fn delete_thread(&self, _working_dir: &Path, thread_id: &str) -> Result<()> {
        match self.inner.try_delete_thread(thread_id).await? {
            DeleteSessionOutcome::Deleted => Ok(()),
            DeleteSessionOutcome::Unsupported => self.delete_local_session(thread_id).await,
        }
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
        self.inner.load_thread(working_dir, thread_id).await
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        self.inner.start(request).await
    }
}

fn is_safe_session_id(thread_id: &str) -> bool {
    if thread_id.is_empty()
        || thread_id.contains('/')
        || thread_id.contains('\\')
        || thread_id.contains('\0')
    {
        return false;
    }
    let mut components = Path::new(thread_id).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn resolve_app_data_dirs(args: &[String], env: &BTreeMap<String, String>) -> Option<Vec<PathBuf>> {
    let gemini_dir = resolve_gemini_dir(args, env)?;
    if let Some(app_data_dir) = flag_value(args, "--app-data-dir", "--app_data_dir") {
        return Some(vec![gemini_dir.join(app_data_dir)]);
    }
    let mut dirs = Vec::with_capacity(1 + FALLBACK_APP_DATA_DIRS.len());
    dirs.push(gemini_dir.join(DEFAULT_APP_DATA_DIR));
    for fallback in FALLBACK_APP_DATA_DIRS {
        dirs.push(gemini_dir.join(fallback));
    }
    Some(dirs)
}

fn resolve_gemini_dir(args: &[String], env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(dir) = flag_value(args, "--gemini-dir", "--gemini_dir") {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            return Some(path);
        }
        return resolve_home_dir(env).map(|home| home.join(path));
    }
    resolve_home_dir(env).map(|home| home.join(DEFAULT_GEMINI_DIR))
}

fn flag_value<'a>(args: &'a [String], hyphen_flag: &str, underscore_flag: &str) -> Option<&'a str> {
    let hyphen_prefix = format!("{hyphen_flag}=");
    let underscore_prefix = format!("{underscore_flag}=");
    let mut resolved = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg
            .strip_prefix(&hyphen_prefix)
            .or_else(|| arg.strip_prefix(&underscore_prefix))
        {
            if !value.is_empty() {
                resolved = Some(value);
            }
        } else if (arg == hyphen_flag || arg == underscore_flag)
            && let Some(value) = iter.next()
            && !value.is_empty()
        {
            resolved = Some(value.as_str());
        }
    }
    resolved
}

fn resolve_home_dir(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = env.get(key).filter(|value| !value.is_empty()) {
            return Some(PathBuf::from(value));
        }
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn remove_local_session_files(app_data_dirs: &[PathBuf], thread_id: &str) -> Result<()> {
    for app_data_dir in app_data_dirs {
        let conversations = app_data_dir.join("conversations");
        for file_name in [
            format!("{thread_id}.db"),
            format!("{thread_id}.db-wal"),
            format!("{thread_id}.db-shm"),
            format!("{thread_id}.db-journal"),
            format!("{thread_id}.pb"),
        ] {
            remove_file_if_exists(&conversations.join(file_name))?;
        }
        remove_file_if_exists(
            &app_data_dir
                .join("annotations")
                .join(format!("{thread_id}.pbtxt")),
        )?;
        remove_file_if_exists(
            &app_data_dir
                .join("presence")
                .join(format!("{thread_id}.lock")),
        )?;
        remove_file_if_exists(
            &app_data_dir
                .join("voice_chats")
                .join(format!("{thread_id}.json")),
        )?;
        remove_dir_if_exists(&app_data_dir.join("brain").join(thread_id))?;
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not remove {}", path.display())),
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not remove {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use t2code_harness::Harness;
    use t2code_harness_acp::AcpHarness;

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
    fn resolves_default_and_overridden_app_data_dirs() {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), "/tmp/fake-home".to_owned());

        let defaults = resolve_app_data_dirs(&["acp".to_owned()], &env).unwrap();
        assert_eq!(
            defaults,
            vec![
                PathBuf::from("/tmp/fake-home/.gemini/antigravity-cli"),
                PathBuf::from("/tmp/fake-home/.gemini/antigravity"),
                PathBuf::from("/tmp/fake-home/.gemini/antigravity-ide"),
            ]
        );

        let relative_gemini = resolve_app_data_dirs(
            &[
                "acp".to_owned(),
                "--gemini-dir".to_owned(),
                ".custom-gemini".to_owned(),
            ],
            &env,
        )
        .unwrap();
        assert_eq!(
            relative_gemini[0],
            PathBuf::from("/tmp/fake-home/.custom-gemini/antigravity-cli")
        );

        let explicit = resolve_app_data_dirs(
            &[
                "acp".to_owned(),
                "--gemini_dir=/var/data/gemini".to_owned(),
                "--app-data-dir=custom-store".to_owned(),
            ],
            &env,
        )
        .unwrap();
        assert_eq!(
            explicit,
            vec![PathBuf::from("/var/data/gemini/custom-store")]
        );
    }

    #[test]
    fn validates_session_ids_before_touching_filesystem() {
        assert!(is_safe_session_id("f9527090-8f65-4a77-b0c8-ab6e9f67be75"));
        assert!(!is_safe_session_id(""));
        assert!(!is_safe_session_id("."));
        assert!(!is_safe_session_id(".."));
        assert!(!is_safe_session_id("../other"));
        assert!(!is_safe_session_id("a/b"));
        assert!(!is_safe_session_id("a\\b"));
        assert!(!is_safe_session_id("bad\0id"));
    }

    #[test]
    fn removes_local_session_files_across_stores_without_touching_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let cli_dir = dir.path().join("antigravity-cli");
        let desktop_dir = dir.path().join("antigravity");

        let target = "11111111-1111-1111-1111-111111111111";
        let keeper = "22222222-2222-2222-2222-222222222222";

        for base in [&cli_dir, &desktop_dir] {
            fs::create_dir_all(base.join("conversations")).unwrap();
            fs::create_dir_all(base.join("annotations")).unwrap();
            fs::create_dir_all(base.join("presence")).unwrap();
            fs::create_dir_all(base.join("voice_chats")).unwrap();
            fs::create_dir_all(base.join("brain").join(target).join("scratch")).unwrap();
            fs::create_dir_all(base.join("brain").join(keeper)).unwrap();

            for ext in ["db", "db-wal", "db-shm", "db-journal", "pb"] {
                fs::write(
                    base.join("conversations").join(format!("{target}.{ext}")),
                    b"x",
                )
                .unwrap();
                fs::write(
                    base.join("conversations").join(format!("{keeper}.{ext}")),
                    b"y",
                )
                .unwrap();
            }
            fs::write(
                base.join("annotations").join(format!("{target}.pbtxt")),
                b"a",
            )
            .unwrap();
            fs::write(
                base.join("annotations").join(format!("{keeper}.pbtxt")),
                b"b",
            )
            .unwrap();
            fs::write(base.join("presence").join(format!("{target}.lock")), b"a").unwrap();
            fs::write(base.join("presence").join(format!("{keeper}.lock")), b"b").unwrap();
            fs::write(
                base.join("voice_chats").join(format!("{target}.json")),
                b"{}",
            )
            .unwrap();
            fs::write(
                base.join("voice_chats").join(format!("{keeper}.json")),
                b"{}",
            )
            .unwrap();
            fs::write(
                base.join("brain").join(target).join("scratch/note.md"),
                b"n",
            )
            .unwrap();
            fs::write(base.join("brain").join(keeper).join("note.md"), b"k").unwrap();
        }

        remove_local_session_files(&[cli_dir.clone(), desktop_dir.clone()], target).unwrap();
        // Deleting an already-removed session succeeds cleanly.
        remove_local_session_files(&[cli_dir.clone(), desktop_dir.clone()], target).unwrap();

        for base in [&cli_dir, &desktop_dir] {
            for ext in ["db", "db-wal", "db-shm", "db-journal", "pb"] {
                assert!(
                    !base
                        .join("conversations")
                        .join(format!("{target}.{ext}"))
                        .exists()
                );
                assert!(
                    base.join("conversations")
                        .join(format!("{keeper}.{ext}"))
                        .exists()
                );
            }
            assert!(
                !base
                    .join("annotations")
                    .join(format!("{target}.pbtxt"))
                    .exists()
            );
            assert!(
                base.join("annotations")
                    .join(format!("{keeper}.pbtxt"))
                    .exists()
            );
            assert!(
                !base
                    .join("presence")
                    .join(format!("{target}.lock"))
                    .exists()
            );
            assert!(
                base.join("presence")
                    .join(format!("{keeper}.lock"))
                    .exists()
            );
            assert!(
                !base
                    .join("voice_chats")
                    .join(format!("{target}.json"))
                    .exists()
            );
            assert!(
                base.join("voice_chats")
                    .join(format!("{keeper}.json"))
                    .exists()
            );
            assert!(!base.join("brain").join(target).exists());
            assert!(base.join("brain").join(keeper).join("note.md").exists());
        }
    }

    /// Writes a shell script that acts as a minimal ACP agent.
    ///
    /// It answers `initialize` with `session_capabilities` and `session/delete` with an empty
    /// result, echoing each request's `id`. It appends every `session/delete` request line to
    /// `delete_log`.
    #[cfg(unix)]
    fn write_mock_acp_script(
        dir: &Path,
        name: &str,
        session_capabilities: &str,
        delete_log: &Path,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let body = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\("[^"]*"\|[0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"sessionCapabilities":{session_capabilities}}}}}}}\n' "$id"
      ;;
    *'"method":"session/delete"'*)
      printf '%s\n' "$line" >> "{log}"
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
"#,
            log = delete_log.display()
        );
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_thread_falls_back_to_local_storage_when_acp_delete_is_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_dir = dir.path().join("gemini");
        let conv_dir = gemini_dir.join("antigravity-cli/conversations");
        let brain_dir = gemini_dir.join("antigravity-cli/brain/sess-local");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&brain_dir).unwrap();
        let db_path = conv_dir.join("sess-local.db");
        fs::write(&db_path, b"sqlite").unwrap();

        let delete_log = dir.path().join("deleted.log");
        let script = write_mock_acp_script(
            dir.path(),
            "mock-agy-no-delete",
            r#"{"list":{},"load":{}}"#,
            &delete_log,
        );

        let harness = AntigravityHarness::with_command(
            &script,
            ["acp", "--gemini-dir", gemini_dir.to_str().unwrap()],
        );
        harness
            .delete_thread(dir.path(), "sess-local")
            .await
            .unwrap();

        assert!(!db_path.exists());
        assert!(!brain_dir.exists());
        assert!(!delete_log.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_thread_prefers_acp_delete_when_agent_advertises_it() {
        let dir = tempfile::tempdir().unwrap();
        let gemini_dir = dir.path().join("gemini");
        let conv_dir = gemini_dir.join("antigravity-cli/conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let db_path = conv_dir.join("sess-acp.db");
        fs::write(&db_path, b"sqlite").unwrap();
        let delete_log = dir.path().join("deleted.log");

        let script = write_mock_acp_script(
            dir.path(),
            "mock-agy-with-delete",
            r#"{"delete":{}}"#,
            &delete_log,
        );

        let harness = AntigravityHarness::with_command(
            &script,
            ["acp", "--gemini-dir", gemini_dir.to_str().unwrap()],
        );
        harness.delete_thread(dir.path(), "sess-acp").await.unwrap();

        let logged = fs::read_to_string(&delete_log).unwrap();
        assert!(logged.contains("sess-acp"));
        assert!(db_path.exists());
    }
}
