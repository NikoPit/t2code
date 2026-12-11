pub mod conversation;
mod json_store;
pub mod threads;
mod unread_thread_store;
mod worktrees;

pub use t2code_config::Config;
pub use worktrees::WorktreeMode;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::path::{Path, PathBuf};

use t2code_harness::{HarnessId, HarnessSet, ModelSettings};

pub struct App {
    working_dir: PathBuf,
    threads: threads::Threads,
    conversation: conversation::Conversation,
    worktree_settings: worktrees::WorktreeSettings,
    new_thread_harness_id: Option<HarnessId>,
    new_thread_settings: ModelSettings,
    config: Config,
}

impl App {
    pub fn new(working_dir: PathBuf, config: Config) -> Self {
        Self {
            worktree_settings: worktrees::WorktreeSettings::new(&working_dir),
            working_dir,
            threads: threads::Threads::new(),
            conversation: conversation::Conversation::new(),
            new_thread_harness_id: None,
            new_thread_settings: ModelSettings::default(),
            config,
        }
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn threads(&self) -> &threads::Threads {
        &self.threads
    }

    pub fn new_thread_harness_id(&self) -> Option<&HarnessId> {
        self.new_thread_harness_id.as_ref()
    }

    pub fn set_new_thread_harness(&mut self, harness_id: Option<HarnessId>) {
        self.new_thread_harness_id = harness_id;
    }

    pub fn new_thread_settings(&self) -> &ModelSettings {
        &self.new_thread_settings
    }

    pub fn set_new_thread_settings(&mut self, settings: ModelSettings) {
        self.new_thread_settings = settings;
    }

    pub fn focused_model_settings(&self) -> &ModelSettings {
        &self
            .conversation
            .focused_session()
            .expect("thread is open")
            .model_settings
    }

    pub fn set_focused_model_settings(&mut self, settings: ModelSettings) {
        if let Some(session) = self.conversation.focused_session_mut() {
            session.model_settings = settings;
        }
    }

    pub fn worktree_mode(&self) -> WorktreeMode {
        self.worktree_settings.mode()
    }

    pub fn toggle_worktrees(&mut self) -> anyhow::Result<()> {
        self.worktree_settings.toggle()
    }

    pub fn worktree_source_directory(&self, working_dir: &Path) -> Option<PathBuf> {
        self.worktree_settings.source_directory(working_dir)
    }

    pub fn conversation(&self) -> &conversation::Conversation {
        &self.conversation
    }

    pub fn set_thread_status(&mut self, status: Option<threads::ThreadStatus>) {
        self.threads.status = status;
    }

    /// Clears the thread status if it is an error and returns whether one was cleared.
    pub fn clear_thread_error(&mut self) -> bool {
        if self
            .threads
            .status
            .as_ref()
            .is_some_and(|status| status.kind == threads::StatusKind::Error)
        {
            self.threads.status = None;
            true
        } else {
            false
        }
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

    pub fn load_unread_thread_store(
        &mut self,
        harness_id: HarnessId,
        path: PathBuf,
    ) -> anyhow::Result<()> {
        self.conversation.load_unread_thread_store(harness_id, path)
    }

    pub fn take_failed_follow_up(&mut self) -> Option<conversation::PendingFollowUp> {
        self.conversation.take_failed_follow_up()
    }

    /// Loads saved app state for all configured harnesses before threads are fetched.
    /// Kept separate from `initialize` so a UI can load threads in the background.
    pub fn load_state(&mut self, harnesses: &(impl HarnessSet + ?Sized)) -> anyhow::Result<()> {
        let state_directory = std::env::var_os("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .ok_or_else(|| {
                anyhow::anyhow!("Cannot locate the directory for unread thread state")
            })?;
        self.worktree_settings
            .load(state_directory.join("t2code/worktree-settings.json"))?;
        for harness in harnesses.harnesses() {
            self.conversation.load_unread_thread_store(
                HarnessId::from(harness.id()),
                state_directory
                    .join("t2code")
                    .join(harness.id())
                    .join("unread-threads.json"),
            )?;
        }
        Ok(())
    }

    pub async fn initialize(&mut self, harnesses: &(impl HarnessSet + ?Sized)) {
        self.refresh_threads(harnesses).await;
    }
}

#[cfg(test)]
mod tests {
    use super::App;
    use std::path::PathBuf;
    use t2code_harness::test_support::{TestHarness, test_thread};

    #[tokio::test]
    async fn thread_operations_load_history_without_terminal_state() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.initialize(&harness).await;
        assert_eq!(app.threads.items, vec![test_thread()]);

        app.create_thread(&harness).await.unwrap();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .current_thread,
            Some(test_thread())
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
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

    #[test]
    fn clear_thread_error_only_clears_error_status() {
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        assert!(!app.clear_thread_error());
        assert_eq!(
            app.threads.status,
            Some(crate::threads::ThreadStatus::info("Loading threads"))
        );

        app.set_thread_status(Some(crate::threads::ThreadStatus::error("list failed")));
        assert!(app.clear_thread_error());
        assert!(app.threads.status.is_none());
        assert!(!app.clear_thread_error());
    }
}
