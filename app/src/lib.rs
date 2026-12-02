pub mod conversation;
mod models;
pub mod threads;
mod unread_thread_store;

#[cfg(feature = "test-support")]
pub mod test_support;

use std::path::{Path, PathBuf};

use t2code_harness::{Harness, ModelSettings};

pub struct App {
    working_dir: PathBuf,
    threads: threads::Threads,
    conversation: conversation::Conversation,
    new_thread_settings: ModelSettings,
}

impl App {
    pub fn new(working_dir: PathBuf) -> Self {
        Self {
            working_dir,
            threads: threads::Threads::new(),
            conversation: conversation::Conversation::new(),
            new_thread_settings: ModelSettings::default(),
        }
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    pub fn threads(&self) -> &threads::Threads {
        &self.threads
    }

    pub fn conversation(&self) -> &conversation::Conversation {
        &self.conversation
    }

    pub fn set_thread_status(&mut self, status: Option<threads::ThreadStatus>) {
        self.threads.status = status;
    }

    pub fn mark_focused_completion_seen(&mut self) {
        self.conversation.mark_focused_completion_seen();
    }

    pub fn focus_thread(&mut self, thread: &t2code_harness::HarnessThread) -> bool {
        let focused = self.conversation.focus_thread(thread);
        if focused {
            self.threads.status = None;
        }
        focused
    }

    pub fn open_loaded_thread(
        &mut self,
        thread: t2code_harness::HarnessThread,
        messages: Vec<t2code_harness::ThreadMessage>,
    ) {
        self.conversation.open(thread, messages);
        self.threads.status = None;
    }

    pub fn take_unread_thread_store_error(&mut self) -> Option<anyhow::Error> {
        self.conversation.take_unread_thread_store_error()
    }

    pub fn load_unread_thread_store(&mut self, path: PathBuf) -> anyhow::Result<()> {
        self.conversation.load_unread_thread_store(path)
    }

    pub fn take_failed_follow_up(&mut self) -> Option<conversation::PendingFollowUp> {
        self.conversation.take_failed_follow_up()
    }

    pub fn take_failed_initial_prompt(&mut self) -> Option<String> {
        self.conversation.take_failed_initial_prompt()
    }

    /// Loads saved app state for this harness before threads are fetched.
    /// Kept separate from `initialize` so a UI can load threads in the background.
    pub fn load_state(&mut self, harness: &impl Harness) -> anyhow::Result<()> {
        let state_directory = std::env::var_os("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .ok_or_else(|| {
                anyhow::anyhow!("Cannot locate the directory for unread thread state")
            })?;
        self.conversation.load_unread_thread_store(
            state_directory
                .join("t2code")
                .join(harness.id())
                .join("unread-threads.json"),
        )
    }

    pub async fn initialize(&mut self, harness: &impl Harness) {
        self.refresh_threads(harness).await;
    }
}

#[cfg(test)]
mod tests {
    use super::App;
    use std::path::PathBuf;
    use t2code_harness::test_support::{TestHarness, test_thread};

    #[tokio::test]
    async fn thread_operations_load_history_without_terminal_state() {
        let mut created = test_thread();
        created.id = "new-thread".to_owned();
        let harness = TestHarness {
            created_thread: Some(created.clone()),
            ..TestHarness::default()
        };
        let mut app = App::new(std::env::temp_dir());
        app.initialize(&harness).await;
        assert_eq!(app.threads.items, vec![test_thread()]);

        app.create_thread_draft();
        assert_eq!(app.threads.items, vec![test_thread()]);
        assert!(
            app.conversation
                .focused_session()
                .expect("draft is open")
                .current_thread
                .is_none()
        );
        assert!(harness.started_threads.lock().unwrap().is_empty());

        assert!(app.submit_prompt("first prompt".to_owned(), &harness).await);
        let update = app.next_run_event().await.unwrap();
        app.apply_session_run_update(update.session_id, update.event);
        let mut created_for_run = created.clone();
        created_for_run.preview = "first prompt".to_owned();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .current_thread,
            Some(created_for_run)
        );
        assert_eq!(app.threads.items.len(), 2);
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "first prompt"
        );

        let mut thread = test_thread();
        let working_dir = PathBuf::from("workspace/thread");
        thread.working_dir = Some(working_dir.clone());
        app.open_thread(thread, &harness).await.unwrap();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "Saved prompt"
        );
        assert_eq!(
            &*harness.loaded_threads.lock().unwrap(),
            &[(working_dir, "thread-1".to_owned())]
        );
        assert!(app.threads.status.is_none());
    }
}
