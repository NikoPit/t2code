//! Tracks ended runs whose results the user has not viewed, for the blue `(Unread)` label.
//! Ended runs include failure, cancellation, and disconnection.
//! t2code saves this viewed state across restarts. The harness reports when a run ends.

use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::PathBuf,
};

use anyhow::{Context, Result};
use t2code_harness::HarnessThread;

type ThreadKey = (String, Option<PathBuf>);

/// Stores the unread result flags for all threads, together with file persistence.
/// Membership in `unread` means the thread should display `(Unread)` when idle.
/// Threads outside the set have no unread result, so no per-thread value is needed.
#[derive(Default)]
pub(crate) struct UnreadThreadStore {
    // Each entry stays unread until its conversation is viewed or another prompt is sent.
    unread: HashSet<ThreadKey>,
    // File shared by this harness's threads. None keeps the store in memory for tests.
    storage_path: Option<PathBuf>,
    // A save failure waiting for the UI to report it, separate from any agent run error.
    pub(crate) pending_save_error: Option<anyhow::Error>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use t2code_harness::test_support::test_thread;

    #[test]
    fn separate_instances_preserve_each_others_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("unread.json");
        let mut first = UnreadThreadStore::load(path.clone()).unwrap();
        let mut second = UnreadThreadStore::load(path.clone()).unwrap();
        let one = test_thread();
        let two = HarnessThread {
            id: "second".to_owned(),
            ..one.clone()
        };
        first.set(&one, true);
        second.set(&two, true);
        first.set(&one, false);
        assert!(first.pending_save_error.is_none());
        assert!(second.pending_save_error.is_none());
        let saved = UnreadThreadStore::load(path).unwrap();
        assert!(!saved.contains(&one));
        assert!(saved.contains(&two));
    }

    #[test]
    fn startup_reports_storage_failures_and_preserves_invalid_files() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("blocked");
        fs::write(&blocked, "not a directory").unwrap();
        assert!(UnreadThreadStore::load(blocked.join("unread.json")).is_err());

        let invalid = directory.path().join("invalid.json");
        fs::write(&invalid, "invalid JSON").unwrap();
        assert!(UnreadThreadStore::load(invalid.clone()).is_err());
        assert_eq!(fs::read_to_string(invalid).unwrap(), "invalid JSON");
    }
}

impl UnreadThreadStore {
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let mut state = Self {
            unread: HashSet::new(),
            storage_path: Some(path.clone()),
            pending_save_error: None,
        };
        // Check writes at startup so a session cannot silently use an unwritable store.
        state.unread = state.save_change(None).with_context(|| {
            format!(
                "Could not initialize unread thread state at {}",
                path.display()
            )
        })?;
        Ok(state)
    }

    fn read(path: &std::path::Path) -> Result<HashSet<ThreadKey>> {
        match fs::read(path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("Could not read unread thread state")
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(HashSet::new()),
            Err(error) => Err(error).context("Could not load unread thread state"),
        }
    }

    pub(crate) fn contains(&self, thread: &HarnessThread) -> bool {
        self.unread
            .contains(&(thread.id.clone(), thread.working_dir.clone()))
    }

    pub(crate) fn set(&mut self, thread: &HarnessThread, unread: bool) {
        let key = (thread.id.clone(), thread.working_dir.clone());
        let changed = if unread {
            self.unread.insert(key.clone())
        } else {
            self.unread.remove(&key)
        };
        if changed && let Err(error) = self.save_change(Some((key, unread))) {
            self.pending_save_error = Some(error.context("Could not save unread thread state"));
        }
    }

    fn save_change(&self, change: Option<(ThreadKey, bool)>) -> Result<HashSet<ThreadKey>> {
        let Some(path) = &self.storage_path else {
            return Ok(self.unread.clone());
        };
        let parent = path
            .parent()
            .context("Unread state path has no parent directory")?;
        fs::create_dir_all(parent)?;
        // Merge under a lock so separate app instances do not overwrite each other's threads.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut entries = Self::read(path)?;
        if let Some((key, unread)) = change {
            if unread {
                entries.insert(key);
            } else {
                entries.remove(&key);
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&serde_json::to_vec(&entries)?)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(entries)
    }
}
