use anyhow::Result;
use std::path::PathBuf;

use super::{App, status::StatusMessage};
use crate::harness::{Harness, HarnessThread};

#[derive(Default)]
pub(crate) struct Threads {
    pub(crate) items: Vec<HarnessThread>,
    pub(crate) status: Option<StatusMessage>,
}

impl Threads {
    pub(super) fn new() -> Self {
        Self {
            status: Some(StatusMessage::info("Loading threads")),
            ..Self::default()
        }
    }
}

fn group_threads_by_directory(threads: Vec<HarnessThread>) -> Vec<HarnessThread> {
    let mut groups = Vec::<(Option<PathBuf>, Vec<HarnessThread>)>::new();
    for thread in threads {
        let directory = thread.working_dir.clone();
        if let Some((_, group)) = groups.iter_mut().find(|(path, _)| *path == directory) {
            group.push(thread);
        } else {
            groups.push((directory, vec![thread]));
        }
    }
    groups
        .into_iter()
        .flat_map(|(_, threads)| threads)
        .collect()
}

impl App {
    pub(crate) async fn refresh_threads(&mut self, harness: &impl Harness) -> bool {
        self.threads.status = Some(StatusMessage::info("Loading threads"));
        match harness.list_threads(&self.working_dir).await {
            Ok(items) => {
                self.threads.items = group_threads_by_directory(items);
                self.threads.status = None;
                true
            }
            Err(error) => {
                self.threads.status = Some(StatusMessage::error(format!(
                    "Could not load threads: {error:#}"
                )));
                false
            }
        }
    }

    pub(crate) async fn create_thread(&mut self, harness: &impl Harness) -> Result<()> {
        self.threads.status = Some(StatusMessage::info("Creating thread"));
        match harness.create_thread(&self.working_dir).await {
            Ok(thread) => {
                self.conversation.open(thread, Vec::new());
                self.threads.status = None;
                Ok(())
            }
            Err(error) => {
                self.threads.status = Some(StatusMessage::error(error.to_string()));
                Err(error)
            }
        }
    }

    pub(crate) async fn open_thread(
        &mut self,
        thread: HarnessThread,
        harness: &impl Harness,
    ) -> Result<()> {
        self.threads.status = Some(StatusMessage::info("Loading conversation"));
        let working_dir = thread.working_dir.as_deref().unwrap_or(&self.working_dir);
        match harness.load_thread(working_dir, &thread.id).await {
            Ok(messages) => {
                self.conversation.open(thread, messages);
                self.threads.status = None;
                Ok(())
            }
            Err(error) => {
                self.threads.status = Some(StatusMessage::error(error.to_string()));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, working_dir: &str) -> HarnessThread {
        HarnessThread {
            id: id.to_owned(),
            name: None,
            preview: String::new(),
            working_dir: Some(PathBuf::from(working_dir)),
        }
    }

    #[test]
    fn groups_threads_without_changing_the_order_within_each_directory() {
        let grouped = group_threads_by_directory(vec![
            thread("first-1", "first"),
            thread("second", "second"),
            thread("first-2", "first"),
        ]);

        let ids = grouped
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first-1", "first-2", "second"]);
    }
}
