pub(crate) mod conversation;
pub(crate) mod status;
pub(crate) mod threads;

#[cfg(test)]
mod tests;

use std::path::PathBuf;

use crate::harness::Harness;

pub(crate) struct App {
    pub(crate) working_dir: PathBuf,
    pub(crate) threads: threads::Threads,
    pub(crate) conversation: conversation::Conversation,
}

impl App {
    pub(crate) fn new(working_dir: PathBuf) -> Self {
        Self {
            working_dir,
            threads: threads::Threads::new(),
            conversation: conversation::Conversation::new(),
        }
    }

    pub(crate) async fn initialize(&mut self, harness: &impl Harness) {
        self.refresh_threads(harness).await;
    }
}
