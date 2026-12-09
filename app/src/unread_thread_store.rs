//! Tracks ended runs whose results the user has not viewed, for the blue `(Unread)` label.
//! Ended runs include failure, cancellation, and disconnection.
//! t2code saves this viewed state across restarts. The harness reports when a run ends.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::PathBuf,
};

use anyhow::{Context, Result};
use t2code_harness::HarnessThread;

type ThreadKey = (String, Option<PathBuf>);

/// Stores unread flags for a single harness, backed by an optional file on disk.
#[derive(Default)]
struct HarnessUnreadStore {
    unread: HashSet<ThreadKey>,
    storage_path: Option<PathBuf>,
    pending_save_error: Option<anyhow::Error>,
}

impl HarnessUnreadStore {
    fn load(path: PathBuf) -> Result<Self> {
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

    fn contains(&self, thread: &HarnessThread) -> bool {
        self.unread
            .contains(&(thread.id.clone(), thread.working_dir.clone()))
    }

    fn set(&mut self, thread: &HarnessThread, unread: bool) {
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

/// Stores the unread result flags for all threads across harnesses, together with file persistence.
/// Membership in `unread` means the thread should display `(Unread)` when idle.
/// Threads outside the set have no unread result, so no per-thread value is needed.
#[derive(Default)]
pub(crate) struct UnreadThreadStore {
    // Per-harness stores persisted under `t2code/<harness_id>/unread-threads.json`.
    per_harness: HashMap<String, HarnessUnreadStore>,
    // Single-file override used by tests calling `load_unread_thread_store(path)`.
    fallback: Option<HarnessUnreadStore>,
}

impl UnreadThreadStore {
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        Ok(Self {
            per_harness: HashMap::new(),
            fallback: Some(HarnessUnreadStore::load(path)?),
        })
    }

    pub(crate) fn load_for_harness(&mut self, harness_id: &str, path: PathBuf) -> Result<()> {
        let store = HarnessUnreadStore::load(path)?;
        self.per_harness.insert(harness_id.to_owned(), store);
        Ok(())
    }

    pub(crate) fn take_pending_save_error(&mut self) -> Option<anyhow::Error> {
        if let Some(fallback) = &mut self.fallback
            && let Some(error) = fallback.pending_save_error.take()
        {
            return Some(error);
        }
        for store in self.per_harness.values_mut() {
            if let Some(error) = store.pending_save_error.take() {
                return Some(error);
            }
        }
        None
    }

    pub(crate) fn contains(&self, thread: &HarnessThread) -> bool {
        if let Some(store) = self.per_harness.get(&thread.harness_id) {
            return store.contains(thread);
        }
        self.fallback
            .as_ref()
            .is_some_and(|store| store.contains(thread))
    }

    pub(crate) fn set(&mut self, thread: &HarnessThread, unread: bool) {
        if let Some(store) = self.per_harness.get_mut(&thread.harness_id) {
            store.set(thread, unread);
            return;
        }
        if let Some(fallback) = &mut self.fallback {
            fallback.set(thread, unread);
            return;
        }
        self.per_harness
            .entry(thread.harness_id.clone())
            .or_default()
            .set(thread, unread);
    }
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
        assert!(first.take_pending_save_error().is_none());
        assert!(second.take_pending_save_error().is_none());
        let saved = UnreadThreadStore::load(path).unwrap();
        assert!(!saved.contains(&one));
        assert!(saved.contains(&two));
    }

    #[test]
    fn per_harness_stores_isolate_colliding_thread_ids() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = UnreadThreadStore::default();
        store
            .load_for_harness("codex", directory.path().join("codex/unread.json"))
            .unwrap();
        store
            .load_for_harness(
                "antigravity",
                directory.path().join("antigravity/unread.json"),
            )
            .unwrap();
        let codex_thread = HarnessThread {
            harness_id: "codex".to_owned(),
            ..test_thread()
        };
        let antigravity_thread = HarnessThread {
            harness_id: "antigravity".to_owned(),
            ..test_thread()
        };
        store.set(&codex_thread, true);
        assert!(store.contains(&codex_thread));
        assert!(!store.contains(&antigravity_thread));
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
