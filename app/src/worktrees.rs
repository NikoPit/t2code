use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

struct Repository {
    root: PathBuf,
    common_dir: PathBuf,
}

impl Repository {
    fn discover(working_dir: &Path) -> Result<Self> {
        Ok(Self {
            root: git_path(working_dir, "--show-toplevel")?.canonicalize()?,
            common_dir: git_path(working_dir, "--git-common-dir")?.canonicalize()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeMode {
    Unavailable,
    Off,
    On,
}

/// Stores the current repository's preference for creating threads in worktrees.
pub(crate) struct WorktreeSettings {
    repository: Option<Repository>,
    enabled: bool,
    storage_path: Option<PathBuf>,
}

impl WorktreeSettings {
    pub(crate) fn new(working_dir: &Path) -> Self {
        Self {
            repository: Repository::discover(working_dir).ok(),
            enabled: false,
            storage_path: None,
        }
    }

    pub(crate) fn mode(&self) -> WorktreeMode {
        match (&self.repository, self.enabled) {
            (None, _) => WorktreeMode::Unavailable,
            (Some(_), false) => WorktreeMode::Off,
            (Some(_), true) => WorktreeMode::On,
        }
    }

    pub(crate) fn source_directory(&self, working_dir: &Path) -> Option<PathBuf> {
        let repository = self.repository.as_ref()?;
        let worktrees = repository.common_dir.join("t2code/worktrees");
        let relative = working_dir.strip_prefix(&worktrees).ok()?;
        let mut components = relative.components();
        let name = components.next()?.as_os_str();
        if !name.to_string_lossy().starts_with("thread-") {
            return None;
        }
        let worktree = worktrees.join(name);
        if !worktree.join(".git").is_file() {
            return None;
        }
        Some(repository.root.join(components.as_path()))
    }

    pub(crate) fn load(&mut self, path: PathBuf) -> Result<()> {
        let settings = read_settings(&path)?;
        self.enabled = self.repository.as_ref().is_some_and(|repository| {
            settings
                .get(&repository.common_dir)
                .copied()
                .unwrap_or(false)
        });
        self.storage_path = Some(path);
        Ok(())
    }

    pub(crate) fn toggle(&mut self) -> Result<()> {
        let repository = self
            .repository
            .as_ref()
            .context("Worktrees are unavailable outside a Git repository")?;
        let enabled = !self.enabled;
        if let Some(path) = &self.storage_path {
            let parent = path
                .parent()
                .context("Worktree settings have no parent directory")?;
            fs::create_dir_all(parent)?;
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path.with_extension("lock"))?;
            lock.lock()?;
            let mut settings = read_settings(path)?;
            settings.insert(repository.common_dir.clone(), enabled);
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(&serde_json::to_vec(&settings)?)?;
            file.as_file().sync_all()?;
            file.persist(path)?;
        }
        self.enabled = enabled;
        Ok(())
    }
}

fn read_settings(path: &Path) -> Result<BTreeMap<PathBuf, bool>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Could not read worktree settings"),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).context("Could not load worktree settings"),
    }
}

fn git_path(working_dir: &Path, option: &str) -> Result<PathBuf> {
    let output = Command::new("git")
        .current_dir(working_dir)
        .args(["rev-parse", "--path-format=absolute", option])
        .output()
        .context("Could not run Git")?;
    ensure!(
        output.status.success(),
        "Could not locate the Git repository: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let path = String::from_utf8(output.stdout).context("Git returned a non-UTF-8 path")?;
    Ok(PathBuf::from(path.strip_suffix('\n').unwrap_or(&path)))
}

/// Creates a branch and worktree at HEAD without copying uncommitted changes.
pub(crate) async fn create(working_dir: PathBuf) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let repository = Repository::discover(&working_dir)?;
        let directory = working_dir.canonicalize()?;
        let relative = directory
            .strip_prefix(&repository.root)
            .context("Working directory is outside the Git repository")?;
        let worktrees = repository.common_dir.join("t2code/worktrees");
        fs::create_dir_all(&worktrees).context("Could not create the worktrees directory")?;
        let directory = tempfile::Builder::new()
            .prefix("thread-")
            .tempdir_in(worktrees)?;
        // Git and hooks may write files even if checkout fails. Keep them on error.
        let worktree = directory.keep();
        let branch = format!("t2code/{}", worktree.file_name().unwrap().to_string_lossy());
        let output = Command::new("git")
            .current_dir(&working_dir)
            .args(["worktree", "add", "--quiet", "-b", &branch, "--"])
            .arg(&worktree)
            .arg("HEAD")
            .output()
            .with_context(|| {
                format!(
                    "Could not run Git to create a worktree at {}",
                    worktree.display()
                )
            })?;
        ensure!(
            output.status.success(),
            "Could not create worktree at {}: {}",
            worktree.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let working_dir = worktree.join(relative);
        ensure!(
            working_dir.is_dir(),
            "{} does not exist at HEAD. The worktree was kept at {}",
            working_dir.display(),
            worktree.display()
        );
        Ok(working_dir)
    })
    .await
    .context("Worktree creation task failed")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{git, git_repository};

    #[tokio::test]
    async fn new_worktrees_have_unique_branches_at_head_and_leave_dirty_files_alone() {
        let repository = git_repository();
        let path = repository.path();
        let head = git(path, &["rev-parse", "HEAD"]);
        fs::write(path.join("file.txt"), "uncommitted\n").unwrap();
        fs::write(path.join("untracked.txt"), "untracked\n").unwrap();
        let first = create(path.to_owned()).await.unwrap();
        let second = create(path.join("src")).await.unwrap();

        assert_ne!(first, second.parent().unwrap());
        assert_eq!(git(&first, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&second, &["rev-parse", "HEAD"]), head);
        let first_branch = git(&first, &["branch", "--show-current"]);
        let second_branch = git(&second, &["branch", "--show-current"]);
        assert!(first_branch.starts_with("t2code/thread-"));
        assert_ne!(first_branch, second_branch);
        assert!(first.starts_with(path.canonicalize().unwrap().join(".git/t2code/worktrees")));
        assert_eq!(
            fs::read_to_string(first.join("file.txt")).unwrap(),
            "committed\n"
        );
        assert_eq!(
            fs::read_to_string(second.join("file.txt")).unwrap(),
            "source\n"
        );
        assert!(!first.join("untracked.txt").exists());
        assert_eq!(
            fs::read_to_string(path.join("file.txt")).unwrap(),
            "uncommitted\n"
        );

        let from_linked = create(first).await.unwrap();
        assert_eq!(git(&from_linked, &["rev-parse", "HEAD"]), head);
    }

    #[tokio::test]
    async fn source_directory_maps_managed_worktrees_to_the_original_checkout() {
        let repository = git_repository();
        let source = repository.path().canonicalize().unwrap().join("src");
        let working_dir = create(source.clone()).await.unwrap();
        let settings = WorktreeSettings::new(repository.path());

        assert_eq!(settings.source_directory(&working_dir), Some(source));
        assert_eq!(
            settings.source_directory(&repository.path().canonicalize().unwrap()),
            None
        );
    }

    #[tokio::test]
    async fn preference_is_saved_per_repository_and_shared_by_its_worktrees() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("state/settings.json");
        let first = git_repository();
        let second = git_repository();
        let mut one = WorktreeSettings::new(first.path());
        let mut two = WorktreeSettings::new(second.path());
        one.load(settings.clone()).unwrap();
        two.load(settings.clone()).unwrap();
        assert_eq!(one.mode(), WorktreeMode::Off);
        one.toggle().unwrap();
        assert_eq!(one.mode(), WorktreeMode::On);
        assert_eq!(two.mode(), WorktreeMode::Off);
        two.toggle().unwrap();

        let linked = create(first.path().to_owned()).await.unwrap();
        let mut reopened = WorktreeSettings::new(&linked);
        reopened.load(settings.clone()).unwrap();
        assert_eq!(reopened.mode(), WorktreeMode::On);
        reopened.toggle().unwrap();
        one.load(settings.clone()).unwrap();
        two.load(settings).unwrap();
        assert_eq!(one.mode(), WorktreeMode::Off);
        assert_eq!(two.mode(), WorktreeMode::On);
    }

    #[test]
    fn failed_saves_keep_the_toggle_unchanged_and_preserve_invalid_settings() {
        let repository = git_repository();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let mut settings = WorktreeSettings::new(repository.path());
        settings.load(path.clone()).unwrap();
        fs::write(&path, "invalid JSON").unwrap();
        assert!(settings.toggle().is_err());
        assert_eq!(settings.mode(), WorktreeMode::Off);
        assert_eq!(fs::read_to_string(&path).unwrap(), "invalid JSON");
        assert!(settings.load(path).is_err());
    }

    #[test]
    fn non_repositories_cannot_enable_worktrees() {
        let directory = tempfile::tempdir().unwrap();
        let mut settings = WorktreeSettings::new(directory.path());
        assert_eq!(settings.mode(), WorktreeMode::Unavailable);
        assert!(settings.toggle().is_err());
        assert_eq!(settings.mode(), WorktreeMode::Unavailable);
    }
}
