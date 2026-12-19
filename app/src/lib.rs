pub mod conversation;
mod json_store;
mod new_thread_model;
pub mod threads;
mod unread_thread_store;
mod worktrees;

pub use t2code_config::Config;
pub use worktrees::WorktreeMode;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::path::{Path, PathBuf};

use t2code_harness::{HarnessId, HarnessSet, ModelSettings, PermissionMode};

pub struct App {
    working_dir: PathBuf,
    threads: threads::Threads,
    conversation: conversation::Conversation,
    worktree_settings: worktrees::WorktreeSettings,
    new_thread_model: new_thread_model::NewThreadModelStore,
    config: Config,
}

/// Returns the base directory for t2code state files.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_with(cfg!(windows), |name| std::env::var_os(name))
}

fn state_dir_with(
    is_windows: bool,
    get_var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let non_empty = |name| {
        get_var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(xdg) = non_empty("XDG_STATE_HOME") {
        return Some(xdg);
    }
    if is_windows && let Some(local_app_data) = non_empty("LOCALAPPDATA") {
        return Some(local_app_data);
    }
    non_empty("HOME").map(|home| home.join(".local/state"))
}

impl App {
    pub fn new(working_dir: PathBuf, config: Config) -> Self {
        Self {
            worktree_settings: worktrees::WorktreeSettings::new(&working_dir),
            working_dir,
            threads: threads::Threads::new(),
            conversation: conversation::Conversation::new(config.permission_mode),
            new_thread_model: new_thread_model::NewThreadModelStore::default(),
            config,
        }
    }

    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn focused_permission_mode(&self) -> PermissionMode {
        self.conversation
            .focused_session()
            .map_or(self.config.permission_mode, |session| {
                session.permission_mode
            })
    }

    pub fn set_focused_permission_mode(&mut self, mode: PermissionMode) {
        if let Some(session) = self.conversation.focused_session_mut() {
            session.permission_mode = mode;
        }
    }

    pub fn threads(&self) -> &threads::Threads {
        &self.threads
    }

    pub fn new_thread_harness_id(&self) -> Option<&HarnessId> {
        self.new_thread_model.harness_id()
    }

    pub fn set_new_thread_harness(&mut self, harness_id: Option<HarnessId>) {
        self.new_thread_model.set_harness(harness_id);
    }

    pub fn new_thread_settings(&self) -> &ModelSettings {
        self.new_thread_model.settings()
    }

    pub fn set_new_thread_settings(&mut self, settings: ModelSettings) {
        self.new_thread_model.set_settings(settings);
    }

    pub fn save_new_thread_model(
        &mut self,
        harness_id: Option<HarnessId>,
        settings: ModelSettings,
    ) -> anyhow::Result<()> {
        self.new_thread_model.save(harness_id, settings)
    }

    pub fn load_new_thread_model(&mut self, path: PathBuf) -> anyhow::Result<()> {
        self.new_thread_model.load(path)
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

    pub fn mark_focused_completion_seen(&mut self) {
        self.conversation.mark_focused_completion_seen();
    }

    pub fn focus_thread(&mut self, thread: &t2code_harness::HarnessThread) -> bool {
        let focused = self.conversation.focus_thread(thread);
        if focused {
            self.threads.active_operation = None;
        }
        focused
    }

    pub fn open_loaded_thread(
        &mut self,
        thread: t2code_harness::HarnessThread,
        loaded_thread: t2code_harness::LoadedThread,
    ) {
        self.conversation.open(thread, loaded_thread);
        self.threads.active_operation = None;
        if let Some(session) = self.conversation.focused_session() {
            self.threads.upsert_session_thread(session);
        }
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

    pub fn take_failed_steer(&mut self) -> Option<conversation::PendingSteer> {
        self.conversation.take_failed_steer()
    }

    /// Loads saved app state for all configured harnesses before threads are fetched.
    /// Kept separate from `initialize` so a UI can load threads in the background.
    pub fn load_state(&mut self, harnesses: &(impl HarnessSet + ?Sized)) -> anyhow::Result<()> {
        let state_directory = state_dir().ok_or_else(|| {
            anyhow::anyhow!("Cannot locate the directory for unread thread state")
        })?;
        self.worktree_settings
            .load(state_directory.join("t2code/worktree-settings.json"))?;
        self.new_thread_model
            .load(state_directory.join("t2code/new-thread-model.json"))?;
        if let Some(harness_id) = self.new_thread_model.harness_id()
            && harnesses.harness(harness_id).is_none()
        {
            self.new_thread_model.set_harness(None);
            self.new_thread_model.set_settings(ModelSettings::default());
        }
        for harness in harnesses.harnesses() {
            self.conversation.load_unread_thread_store(
                harness.id().clone(),
                state_directory
                    .join("t2code")
                    .join(harness.id().as_str())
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
        assert!(app.threads.active_operation.is_none());
    }

    #[test]
    fn state_dir_prefers_xdg_then_home_on_unix() {
        let lookup = |vars: &[(&'static str, &'static str)]| {
            let vars = vars.to_vec();
            move |name: &str| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| std::ffi::OsString::from(value))
            }
        };

        assert_eq!(
            super::state_dir_with(
                false,
                lookup(&[
                    ("XDG_STATE_HOME", "/xdg"),
                    ("HOME", "/home/alice"),
                    ("LOCALAPPDATA", r"C:\Users\Alice\AppData\Local"),
                ]),
            ),
            Some(PathBuf::from("/xdg"))
        );
        assert_eq!(
            super::state_dir_with(
                false,
                lookup(&[("XDG_STATE_HOME", ""), ("HOME", "/home/alice")]),
            ),
            Some(PathBuf::from("/home/alice").join(".local/state"))
        );
        assert_eq!(
            super::state_dir_with(
                false,
                lookup(&[("LOCALAPPDATA", r"C:\Users\Alice\AppData\Local")]),
            ),
            None
        );
        assert_eq!(super::state_dir_with(false, lookup(&[("HOME", "")])), None);
    }

    #[test]
    fn state_dir_uses_local_app_data_on_windows() {
        let lookup = |vars: &[(&'static str, &'static str)]| {
            let vars = vars.to_vec();
            move |name: &str| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| std::ffi::OsString::from(value))
            }
        };

        assert_eq!(
            super::state_dir_with(
                true,
                lookup(&[
                    ("XDG_STATE_HOME", r"D:\state"),
                    ("LOCALAPPDATA", r"C:\Users\Alice\AppData\Local"),
                    ("HOME", r"C:\Users\Alice"),
                ]),
            ),
            Some(PathBuf::from(r"D:\state"))
        );
        assert_eq!(
            super::state_dir_with(
                true,
                lookup(&[
                    ("XDG_STATE_HOME", ""),
                    ("LOCALAPPDATA", r"C:\Users\Alice\AppData\Local"),
                    ("HOME", r"C:\Users\Alice"),
                ]),
            ),
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Local"))
        );
        assert_eq!(
            super::state_dir_with(
                true,
                lookup(&[("LOCALAPPDATA", ""), ("HOME", r"C:\Users\Alice")]),
            ),
            Some(PathBuf::from(r"C:\Users\Alice").join(".local/state"))
        );
        assert_eq!(super::state_dir_with(true, lookup(&[])), None);
    }
}
