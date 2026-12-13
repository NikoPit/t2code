use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::Path,
};

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};

/// Reads a JSON state file, returning `T::default()` if the file does not exist yet.
pub(crate) fn read_json<T>(path: &Path, label: &str) -> Result<T>
where
    T: DeserializeOwned + Default,
{
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("Could not read {label}"))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).with_context(|| format!("Could not load {label}")),
    }
}

/// Atomically updates a JSON state file under an advisory lockfile so concurrent instances merge
/// instead of overwriting each other.
pub(crate) fn update_json<T>(path: &Path, label: &str, mutate: impl FnOnce(&mut T)) -> Result<T>
where
    T: Serialize + DeserializeOwned + Default,
{
    let parent = path
        .parent()
        .with_context(|| format!("{label} path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut state: T = read_json(path, label)?;
    mutate(&mut state);
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serde_json::to_vec(&state)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Barrier};

    use super::*;

    #[test]
    fn concurrent_updates_merge_under_the_file_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        let start = Barrier::new(3);

        std::thread::scope(|scope| {
            for value in ["first", "second"] {
                let path = &path;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    update_json::<HashSet<String>>(path, "test state", |entries| {
                        let lock = OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(path.with_extension("lock"))
                            .unwrap();
                        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
                        entries.insert(value.to_owned());
                    })
                    .unwrap();
                });
            }
            start.wait();
        });

        let entries: HashSet<String> = read_json(&path, "test state").unwrap();
        assert_eq!(
            entries,
            HashSet::from(["first".to_owned(), "second".to_owned()])
        );
    }
}
