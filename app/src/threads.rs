use std::{collections::HashSet, future::Future, path::PathBuf, time::Duration};

use crate::conversation::ThreadSession;
use anyhow::{Context, Result};
use futures_util::future::join_all;
use t2code_harness::{HarnessError, HarnessId, HarnessSet, HarnessThread};

/// Result of listing threads for a single harness.
pub struct HarnessThreadListResult {
    pub harness_id: HarnessId,
    pub display_name: String,
    pub result: Result<Vec<HarnessThread>>,
}

/// Result of reconciling per-harness thread listings with existing threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRefreshOutcome {
    /// `true` when at least one harness succeeded and the thread list was updated.
    pub updated: bool,
    /// Error summary when one or more harnesses failed.
    pub error: Option<String>,
}

/// In-flight thread list operation waiting on a harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadOperation {
    Loading,
    Creating,
    Opening { title: String },
    Deleting,
}

impl ThreadOperation {
    pub fn label(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Loading => "Loading threads".into(),
            Self::Creating => "Creating thread".into(),
            Self::Opening { title } => format!("Opening {title}").into(),
            Self::Deleting => "Deleting thread".into(),
        }
    }
}

#[derive(Default)]
pub struct Threads {
    pub items: Vec<HarnessThread>,
    pub active_operation: Option<ThreadOperation>,
}

impl Threads {
    pub fn items(&self) -> &[HarnessThread] {
        &self.items
    }

    pub fn active_operation(&self) -> Option<&ThreadOperation> {
        self.active_operation.as_ref()
    }
}

impl Threads {
    pub(super) fn new() -> Self {
        Self {
            active_operation: Some(ThreadOperation::Loading),
            ..Self::default()
        }
    }

    pub(super) fn upsert_session_thread(&mut self, session: &ThreadSession) {
        let Some(thread) = &session.current_thread else {
            return;
        };
        let position = self
            .items
            .iter()
            .position(|thread| session.matches_thread(thread))
            .unwrap_or(0);
        self.items.retain(|thread| !session.matches_thread(thread));
        self.items
            .insert(position.min(self.items.len()), thread.clone());
        self.items = group_threads_by_directory(std::mem::take(&mut self.items));
    }
}

pub(super) fn group_threads_by_directory(threads: Vec<HarnessThread>) -> Vec<HarnessThread> {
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

/// Lists threads from every harness in `harnesses` concurrently, with an optional per-harness timeout.
pub async fn list_harness_threads(
    working_dir: PathBuf,
    harnesses: &(impl HarnessSet + ?Sized),
    timeout: Option<Duration>,
) -> Vec<HarnessThreadListResult> {
    join_all(harnesses.harnesses().into_iter().map(|harness| {
        let working_dir = working_dir.clone();
        async move {
            let harness_id = HarnessId::from(harness.id());
            let display_name = harness.display_name().to_owned();
            let raw_result = match timeout {
                Some(duration) => {
                    tokio::time::timeout(duration, harness.list_threads(&working_dir))
                        .await
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!(
                                "thread listing timed out after {} seconds",
                                duration.as_secs()
                            ))
                        })
                }
                None => harness.list_threads(&working_dir).await,
            };
            let result = raw_result.map(|mut threads| {
                for thread in &mut threads {
                    thread.harness_id = harness_id.clone();
                }
                threads
            });
            HarnessThreadListResult {
                harness_id,
                display_name,
                result,
            }
        }
    }))
    .await
}

fn thread_title(thread: &HarnessThread) -> &str {
    thread
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| (!thread.preview.trim().is_empty()).then_some(thread.preview.as_str()))
        .unwrap_or("New thread")
}

impl crate::App {
    /// Records the loading operation before a caller starts listing threads.
    pub fn mark_threads_loading(&mut self) {
        self.threads.active_operation = Some(ThreadOperation::Loading);
    }

    /// Lists threads from every harness in `harnesses` and reconciles the results with open
    /// sessions.
    pub async fn refresh_threads(
        &mut self,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> ThreadRefreshOutcome {
        self.mark_threads_loading();
        let results = list_harness_threads(self.working_dir.clone(), harnesses, None).await;
        self.apply_thread_refresh_results(results)
    }

    /// Applies per-harness thread listings and reconciles them with open sessions.
    pub fn apply_thread_refresh_results(
        &mut self,
        results: Vec<HarnessThreadListResult>,
    ) -> ThreadRefreshOutcome {
        self.threads.active_operation = None;
        let total = results.len();
        let mut succeeded_ids = HashSet::new();
        let mut items = Vec::new();
        let mut errors = Vec::new();
        let mut single_error = None;
        let mut any_not_installed = false;

        for entry in results {
            match entry.result {
                Ok(mut threads) => {
                    for thread in &mut threads {
                        if thread.harness_id.is_empty() {
                            thread.harness_id = entry.harness_id.clone();
                        }
                    }
                    succeeded_ids.insert(entry.harness_id);
                    items.extend(threads);
                }
                Err(error) if HarnessError::is_not_installed(&error) => {
                    any_not_installed = true;
                }
                Err(error) => {
                    if total == 1 {
                        single_error = Some(format!("{error:#}"));
                    }
                    errors.push(format!("{}: {error:#}", entry.display_name));
                }
            }
        }

        if succeeded_ids.is_empty() {
            let message = if let Some(error) = single_error {
                format!("Could not load threads: {error}")
            } else if !errors.is_empty() {
                format!("Could not load threads: {}", errors.join("; "))
            } else if any_not_installed {
                "Could not load threads: No harnesses installed".to_owned()
            } else {
                "Could not load threads: No harnesses configured".to_owned()
            };
            return ThreadRefreshOutcome {
                updated: false,
                error: Some(message),
            };
        }

        let preserved = self
            .threads
            .items
            .iter()
            .filter(|thread| !succeeded_ids.contains(&thread.harness_id))
            .cloned()
            .collect::<Vec<_>>();
        items.extend(preserved);

        self.reconcile_refreshed_threads(items, &succeeded_ids);
        let error =
            (!errors.is_empty()).then(|| format!("Could not load threads: {}", errors.join("; ")));
        ThreadRefreshOutcome {
            updated: true,
            error,
        }
    }

    fn reconcile_refreshed_threads(
        &mut self,
        mut items: Vec<HarnessThread>,
        succeeded_harnesses: &HashSet<HarnessId>,
    ) {
        let mut pending = Vec::new();
        for (session_id, session) in self.conversation.sessions_mut() {
            let Some(current) = &session.current_thread else {
                continue;
            };
            let harness_refreshed = succeeded_harnesses.contains(&current.harness_id);
            if !harness_refreshed {
                if session.pending_listing
                    && !items.iter().any(|thread| session.matches_thread(thread))
                {
                    pending.push((*session_id, current.clone()));
                }
                continue;
            }
            // Old IDs can still appear while a backend lists the replacement thread.
            items.retain(|thread| !session.matches_thread(thread) || thread.id == current.id);
            if let Some(thread) = items
                .iter_mut()
                .find(|thread| session.matches_thread(thread) && thread.id == current.id)
            {
                if thread.preview.trim().is_empty() {
                    thread.preview.clone_from(&current.preview);
                }
                if thread.model == "unknown" && current.model != "unknown" {
                    thread.model.clone_from(&current.model);
                }
                if thread.reasoning_effort == "default" && current.reasoning_effort != "default" {
                    thread
                        .reasoning_effort
                        .clone_from(&current.reasoning_effort);
                }
                session.current_thread = Some(thread.clone());
                session.pending_listing = false;
            } else if session.pending_listing {
                pending.push((*session_id, current.clone()));
            }
        }
        pending.sort_by_key(|(session_id, _)| std::cmp::Reverse(*session_id));
        let mut threads = pending
            .into_iter()
            .map(|(_, thread)| thread)
            .chain(items)
            .collect::<Vec<_>>();
        threads.sort_by_key(|thread| self.conversation.thread_state(thread));
        self.threads.items = group_threads_by_directory(threads);
    }

    pub fn open_created_thread(&mut self, thread: HarnessThread) {
        self.conversation.open(thread, Vec::new());
        let session = self
            .conversation
            .focused_session_mut()
            .expect("thread is open");
        session.pending_listing = true;
        session.model_settings = self.new_thread_model.settings().clone();
        self.threads.upsert_session_thread(session);
        self.threads.active_operation = None;
    }

    /// Records the creating operation before a caller asks the harness to create a thread.
    pub fn mark_thread_creation_pending(&mut self) {
        self.threads.active_operation = Some(ThreadOperation::Creating);
    }

    /// Applies a harness creation result and opens the new thread on success.
    pub fn apply_thread_creation_result(&mut self, result: Result<HarnessThread>) -> Result<()> {
        self.threads.active_operation = None;
        match result {
            Ok(thread) => {
                self.open_created_thread(thread);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub async fn create_thread(&mut self, harnesses: &(impl HarnessSet + ?Sized)) -> Result<()> {
        let result = self.prepare_thread_creation(harnesses).await;
        self.apply_thread_creation_result(result)
    }

    /// Records the pending state and returns a future that does not borrow the app.
    pub fn prepare_thread_creation<'a, H: HarnessSet + ?Sized>(
        &mut self,
        harnesses: &'a H,
    ) -> impl Future<Output = Result<HarnessThread>> + use<'a, H> {
        self.mark_thread_creation_pending();
        let working_dir = self.working_dir.clone();
        let settings = self.new_thread_model.settings().clone();
        let harness = harnesses.resolve_harness(self.new_thread_model.harness_id());
        let use_worktree = self.worktree_mode() == crate::WorktreeMode::On;
        async move {
            let harness = harness?;
            if !use_worktree {
                let mut thread = harness.create_thread(&working_dir, &settings).await?;
                if thread.harness_id.is_empty() {
                    thread.harness_id = HarnessId::from(harness.id());
                }
                return Ok(thread);
            }
            let working_dir = crate::worktrees::create(working_dir).await?;
            let mut thread = harness
                .create_thread(&working_dir, &settings)
                .await
                .with_context(|| {
                    format!(
                        "Could not create thread. The worktree was kept at {}",
                        working_dir.display()
                    )
                })?;
            thread.working_dir = Some(working_dir);
            if thread.harness_id.is_empty() {
                thread.harness_id = HarnessId::from(harness.id());
            }
            Ok(thread)
        }
    }

    /// Focuses an open thread or records the pending open operation before a history request.
    /// Returns true when the thread was already open.
    pub fn prepare_thread_open(&mut self, thread: &HarnessThread) -> bool {
        if self.conversation.focus_thread(thread) {
            self.threads.active_operation = None;
            true
        } else {
            self.threads.active_operation = Some(ThreadOperation::Opening {
                title: thread_title(thread).to_owned(),
            });
            false
        }
    }

    /// Applies a history request result and opens the conversation on success.
    pub fn apply_thread_open_result(
        &mut self,
        thread: HarnessThread,
        result: Result<Vec<t2code_harness::ThreadMessage>>,
    ) -> Result<()> {
        self.threads.active_operation = None;
        match result {
            Ok(messages) => {
                self.open_loaded_thread(thread, messages);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub async fn delete_thread(
        &mut self,
        thread: &HarnessThread,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Result<()> {
        self.prepare_thread_deletion(thread).await;
        let working_dir = thread
            .working_dir
            .clone()
            .unwrap_or_else(|| self.working_dir.clone());
        let result = match harnesses.resolve_harness(Some(&thread.harness_id)) {
            Ok(harness) => harness.delete_thread(&working_dir, &thread.id).await,
            Err(error) => Err(error),
        };
        self.apply_thread_deletion_result(thread, result)
    }

    pub async fn prepare_thread_deletion(&mut self, thread: &HarnessThread) {
        self.threads.active_operation = Some(ThreadOperation::Deleting);
        self.shutdown_thread_session(thread).await;
    }

    pub(crate) async fn shutdown_thread_session(&mut self, thread: &HarnessThread) {
        let Some(session_id) = self.conversation.session_id_for_thread(thread) else {
            return;
        };
        if let Some(session) = self.conversation.session_mut(session_id)
            && session.has_active_turn()
            && let Some(handle) = session.session.handle_mut()
        {
            handle.cancel_turn();
        }

        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while self
                .conversation
                .session(session_id)
                .is_some_and(ThreadSession::has_active_turn)
            {
                let Some(update) = self.next_run_event().await else {
                    break;
                };
                self.apply_session_run_update(update.session_id, update.event);
            }
        })
        .await;
        if let Some(session) = self.conversation.session_mut(session_id) {
            session.close_session().await;
        }
        self.conversation.remove_session(session_id);
    }

    /// Applies a harness deletion result to the thread list and active operation.
    pub fn apply_thread_deletion_result(
        &mut self,
        thread: &HarnessThread,
        result: Result<()>,
    ) -> Result<()> {
        self.threads.active_operation = None;
        match result {
            Ok(()) => {
                self.threads
                    .items
                    .retain(|listed| !listed.same_thread(thread));
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub async fn open_thread(
        &mut self,
        thread: HarnessThread,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Result<()> {
        if self.prepare_thread_open(&thread) {
            return Ok(());
        }
        let working_dir = thread.working_dir.as_deref().unwrap_or(&self.working_dir);
        let result = match harnesses.resolve_harness(Some(&thread.harness_id)) {
            Ok(harness) => harness.load_thread(working_dir, &thread.id).await,
            Err(error) => Err(error),
        };
        self.apply_thread_open_result(thread, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use anyhow::Result;
    use async_trait::async_trait;
    use std::path::Path;
    use t2code_harness::test_support::{TestHarness, test_thread};
    use t2code_harness::{Harness, SessionHandle, ThreadMessage};

    #[derive(Clone, Copy)]
    enum Failure {
        List,
        Create,
        Delete,
        Load,
    }

    struct FailingHarness {
        failure: Failure,
        inner: TestHarness,
    }

    #[async_trait]
    impl Harness for FailingHarness {
        fn id(&self) -> &'static str {
            self.inner.id()
        }

        fn display_name(&self) -> &'static str {
            self.inner.display_name()
        }

        async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
            if matches!(self.failure, Failure::List) {
                anyhow::bail!("list failed");
            }
            self.inner.list_threads(working_dir).await
        }

        async fn list_models(&self, working_dir: &Path) -> Result<t2code_harness::ModelCatalog> {
            self.inner.list_models(working_dir).await
        }

        async fn create_thread(
            &self,
            working_dir: &Path,
            settings: &t2code_harness::ModelSettings,
        ) -> Result<HarnessThread> {
            if matches!(self.failure, Failure::Create) {
                anyhow::bail!("create failed");
            }
            self.inner.create_thread(working_dir, settings).await
        }

        async fn delete_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()> {
            if matches!(self.failure, Failure::Delete) {
                anyhow::bail!("delete failed");
            }
            self.inner.delete_thread(working_dir, thread_id).await
        }

        async fn load_thread(
            &self,
            working_dir: &Path,
            thread_id: &str,
        ) -> Result<Vec<ThreadMessage>> {
            if matches!(self.failure, Failure::Load) {
                anyhow::bail!("load failed");
            }
            self.inner.load_thread(working_dir, thread_id).await
        }

        async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle> {
            self.inner.open_session(working_dir, thread_id).await
        }
    }

    fn thread(id: &str, working_dir: &str) -> HarnessThread {
        HarnessThread {
            id: id.to_owned(),
            harness_id: HarnessId::from("test"),
            name: None,
            preview: String::new(),
            working_dir: Some(PathBuf::from(working_dir)),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        }
    }

    fn test_refresh_result(result: Result<Vec<HarnessThread>>) -> Vec<HarnessThreadListResult> {
        vec![HarnessThreadListResult {
            harness_id: HarnessId::from("test"),
            display_name: "Test".to_owned(),
            result,
        }]
    }

    #[tokio::test]
    async fn created_threads_keep_their_model_settings_when_new_thread_defaults_change() {
        for use_worktree in [false, true] {
            let repository = crate::test_support::git_repository();
            let harness = TestHarness::default();
            let mut app = App::new(repository.path().to_owned(), crate::Config::default());
            if use_worktree {
                app.toggle_worktrees().unwrap();
            }
            let settings = t2code_harness::ModelSettings {
                model: Some("chosen-model".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            };
            app.set_new_thread_settings(settings.clone());
            app.create_thread(&harness).await.unwrap();
            app.set_new_thread_settings(t2code_harness::ModelSettings::default());
            assert!(
                app.submit_prompt("work".to_owned(), Vec::new(), &harness)
                    .await
                    .unwrap()
                    .entry_id()
                    .is_some()
            );
            assert_eq!(
                harness.created_settings.lock().unwrap().as_slice(),
                std::slice::from_ref(&settings)
            );
            assert_eq!(*harness.started_settings.lock().unwrap(), [settings]);
        }
    }

    #[tokio::test]
    async fn created_threads_run_in_their_worktrees_and_keep_them_after_deletion() {
        let repository = crate::test_support::git_repository();
        let harness = TestHarness::default();
        let mut app = App::new(repository.path().to_owned(), crate::Config::default());
        app.toggle_worktrees().unwrap();
        app.create_thread(&harness).await.unwrap();
        let thread = app.threads.items[0].clone();
        let worktree = thread.working_dir.as_ref().unwrap();
        assert_ne!(worktree, repository.path());
        assert_eq!(
            harness.created_working_dirs.lock().unwrap().as_slice(),
            std::slice::from_ref(worktree)
        );
        assert!(
            app.submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        assert_eq!(
            harness.started_working_dirs.lock().unwrap().as_slice(),
            std::slice::from_ref(worktree)
        );
        app.delete_thread(&thread, &harness).await.unwrap();
        assert!(worktree.is_dir());
        assert!(app.threads.items.is_empty());

        app.toggle_worktrees().unwrap();
        app.create_thread(&harness).await.unwrap();
        assert_eq!(
            harness.created_working_dirs.lock().unwrap()[1],
            repository.path()
        );
    }

    #[tokio::test]
    async fn failed_worktree_creation_does_not_call_the_harness_or_open_a_thread() {
        let repository = crate::test_support::git_repository();
        std::fs::write(repository.path().join(".git/t2code"), "blocked").unwrap();
        let harness = TestHarness::default();
        let mut app = App::new(repository.path().to_owned(), crate::Config::default());
        app.toggle_worktrees().unwrap();
        let error = app.create_thread(&harness).await.unwrap_err();
        assert!(harness.created_working_dirs.lock().unwrap().is_empty());
        assert!(app.threads.items.is_empty());
        assert!(app.conversation.focused_id().is_none());
        assert!(app.threads.active_operation().is_none());
        assert!(format!("{error:#}").contains("Could not create the worktrees directory"));
    }

    #[tokio::test]
    async fn git_failure_does_not_fall_back_to_the_original_checkout() {
        let repository = tempfile::tempdir().unwrap();
        crate::test_support::git(repository.path(), &["init", "--quiet"]);
        let harness = TestHarness::default();
        let mut app = App::new(repository.path().to_owned(), crate::Config::default());
        app.toggle_worktrees().unwrap();
        let error = app.create_thread(&harness).await.unwrap_err();
        assert!(harness.created_working_dirs.lock().unwrap().is_empty());
        assert!(app.conversation.focused_id().is_none());
        assert!(app.threads.active_operation().is_none());
        assert!(format!("{error:#}").contains("Could not create worktree"));
    }

    #[tokio::test]
    async fn harness_failure_reports_and_preserves_the_created_worktree() {
        let repository = crate::test_support::git_repository();
        let harness = FailingHarness {
            failure: Failure::Create,
            inner: TestHarness::default(),
        };
        let mut app = App::new(repository.path().to_owned(), crate::Config::default());
        app.toggle_worktrees().unwrap();
        let error = format!("{:#}", app.create_thread(&harness).await.unwrap_err());
        assert!(app.conversation.focused_id().is_none());
        assert!(app.threads.active_operation().is_none());
        assert!(error.contains("The worktree was kept at"));
        assert!(error.contains("create failed"));
        let worktrees = repository.path().join(".git/t2code/worktrees");
        let worktree = std::fs::read_dir(worktrees)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(worktree.join("file.txt").is_file());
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

    #[tokio::test]
    async fn new_threads_survive_delayed_listings_and_use_the_first_prompt_as_preview() {
        let harness = TestHarness {
            listed_threads: Some(Vec::new()),
            ..TestHarness::default()
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let created = thread("new-thread", "workspace");
        app.open_created_thread(created.clone());
        assert_eq!(app.threads.items, [created]);

        assert!(
            app.submit_prompt(
                "  first message\nmore text  ".to_owned(),
                Vec::new(),
                &harness
            )
            .await
            .unwrap()
            .entry_id()
            .is_some()
        );
        assert_eq!(app.threads.items[0].preview, "first message");
        for _ in 0..2 {
            assert!(app.refresh_threads(&harness).await.updated);
            assert_eq!(app.threads.items.len(), 1);
            assert_eq!(app.threads.items[0].id, "new-thread");
            assert_eq!(app.threads.items[0].preview, "first message");
        }

        let mut listed = app.threads.items[0].clone();
        listed.name = Some("Backend title".to_owned());
        listed.preview = "Backend preview".to_owned();
        assert!(
            app.apply_thread_refresh_results(test_refresh_result(Ok(vec![listed.clone()])))
                .updated
        );
        assert_eq!(app.threads.items, [listed.clone()]);
        assert_eq!(
            app.conversation
                .focused_session()
                .unwrap()
                .current_thread
                .as_ref(),
            Some(&listed)
        );

        // Once listed, a later omission can represent an archived thread.
        assert!(app.refresh_threads(&harness).await.updated);
        assert!(app.threads.items.is_empty());
    }

    #[test]
    fn thread_refresh_preserves_known_model_and_reasoning_effort() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let mut known = thread("thread-1", "workspace");
        known.model = "GPT-5".to_owned();
        known.reasoning_effort = "high".to_owned();
        app.open_created_thread(known.clone());

        let mut refreshed = thread("thread-1", "workspace");
        refreshed.name = Some("Saved title".to_owned());
        assert!(
            app.apply_thread_refresh_results(test_refresh_result(Ok(vec![refreshed])))
                .updated
        );

        let current = app
            .conversation
            .focused_session()
            .unwrap()
            .current_thread
            .as_ref()
            .unwrap();
        assert_eq!(current.name.as_deref(), Some("Saved title"));
        assert_eq!(current.model, "GPT-5");
        assert_eq!(current.reasoning_effort, "high");
        assert_eq!(app.threads.items[0].model, "GPT-5");
        assert_eq!(app.threads.items[0].reasoning_effort, "high");
    }

    #[test]
    fn replacement_ids_remove_aliases_and_wait_for_the_current_id_to_be_listed() {
        use t2code_harness::RunEvent;

        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let original = thread("turnless-thread", "workspace");
        let other_directory = thread("turnless-thread", "other-workspace");
        app.open_created_thread(original.clone());
        let session_id = app.conversation.focused_id().unwrap();
        app.apply_thread_refresh_results(test_refresh_result(Ok(vec![
            original.clone(),
            other_directory.clone(),
        ])));

        // The event can arrive after the user focuses a different conversation.
        app.conversation.open(other_directory.clone(), Vec::new());
        let replacement = HarnessThread {
            id: "persisted-thread".to_owned(),
            ..original.clone()
        };
        app.threads.items.push(replacement.clone());
        app.apply_session_run_update(
            session_id,
            Some(RunEvent::ThreadIdChanged(replacement.id.clone())),
        );
        assert_eq!(
            app.threads.items,
            [replacement.clone(), other_directory.clone()]
        );

        app.apply_thread_refresh_results(test_refresh_result(Ok(vec![
            original.clone(),
            other_directory.clone(),
        ])));
        assert_eq!(
            app.threads.items,
            [replacement.clone(), other_directory.clone()]
        );
        app.apply_thread_refresh_results(test_refresh_result(Ok(vec![other_directory.clone()])));
        assert_eq!(
            app.threads.items,
            [replacement.clone(), other_directory.clone()]
        );

        let listed = HarnessThread {
            name: Some("Saved title".to_owned()),
            ..replacement
        };
        app.apply_thread_refresh_results(test_refresh_result(Ok(vec![
            original,
            listed.clone(),
            other_directory.clone(),
        ])));
        assert_eq!(app.threads.items, [listed.clone(), other_directory.clone()]);
        app.apply_thread_refresh_results(test_refresh_result(Ok(vec![other_directory])));
        assert!(
            !app.threads
                .items
                .iter()
                .any(|thread| thread.id == listed.id)
        );
    }

    #[test]
    fn pending_threads_keep_a_stable_order_and_survive_listing_errors() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let first = thread("first", "workspace");
        let second = thread("second", "other-workspace");
        let third = thread("third", "workspace");
        app.open_created_thread(first.clone());
        app.open_created_thread(second.clone());
        app.open_created_thread(third.clone());
        let expected = vec![third, first, second];

        for _ in 0..2 {
            assert!(
                app.apply_thread_refresh_results(test_refresh_result(Ok(Vec::new())))
                    .updated
            );
            assert_eq!(app.threads.items, expected);
        }
        assert!(
            !app.apply_thread_refresh_results(test_refresh_result(Err(anyhow::anyhow!("offline"))))
                .updated
        );
        assert_eq!(app.threads.items, expected);
    }

    #[tokio::test]
    async fn thread_operation_failures_report_errors_and_preserve_existing_state() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.initialize(&TestHarness::default()).await;
        app.conversation.open(
            test_thread(),
            vec![ThreadMessage {
                id: "saved-message".into(),
                content: t2code_harness::ThreadMessageContent::User {
                    text: "keep this".to_owned(),
                    images: Vec::new(),
                },
            }],
        );

        let create_harness = FailingHarness {
            failure: Failure::Create,
            inner: TestHarness::default(),
        };
        let error = app.create_thread(&create_harness).await.unwrap_err();
        assert_eq!(format!("{error:#}"), "create failed");
        assert!(app.threads.active_operation.is_none());
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "thread-1"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "keep this"
        );

        let load_harness = FailingHarness {
            failure: Failure::Load,
            inner: TestHarness::default(),
        };
        let previous_thread = app
            .conversation
            .focused_session()
            .expect("thread is open")
            .current_thread
            .as_ref()
            .unwrap()
            .clone();
        let mut other_thread = test_thread();
        other_thread.id = "thread-2".to_owned();
        let error = app
            .open_thread(other_thread, &load_harness)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "load failed");
        assert!(app.threads.active_operation.is_none());
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap(),
            &previous_thread
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "keep this"
        );

        let list_harness = FailingHarness {
            failure: Failure::List,
            inner: TestHarness::default(),
        };
        let outcome = app.refresh_threads(&list_harness).await;
        assert!(!outcome.updated);
        assert_eq!(
            outcome.error.as_deref(),
            Some("Could not load threads: list failed")
        );
        assert!(app.threads.active_operation.is_none());
        assert_eq!(app.threads.items, vec![test_thread()]);
    }

    #[tokio::test]
    async fn deleting_a_thread_removes_it_after_backend_success() {
        let thread = thread("delete-me", "workspace");
        let harness = TestHarness {
            listed_threads: Some(vec![thread.clone()]),
            ..TestHarness::default()
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        assert!(app.refresh_threads(&harness).await.updated);

        app.delete_thread(&thread, &harness).await.unwrap();

        assert!(app.threads.items.is_empty());
        assert_eq!(
            &*harness.deleted_threads.lock().unwrap(),
            &[(PathBuf::from("workspace"), "delete-me".to_owned())]
        );
        assert!(app.refresh_threads(&harness).await.updated);
        assert!(app.threads.items.is_empty());
    }

    #[tokio::test]
    async fn deleting_an_open_thread_shuts_down_the_session_first() {
        let thread = thread("open-thread", "workspace");
        let harness = TestHarness {
            listed_threads: Some(vec![thread.clone()]),
            ..TestHarness::default()
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.refresh_threads(&harness).await;
        app.open_thread(thread.clone(), &harness).await.unwrap();

        app.delete_thread(&thread, &harness).await.unwrap();

        assert!(!app.conversation.is_thread_open(&thread));
        assert_eq!(
            &*harness.deleted_threads.lock().unwrap(),
            &[(PathBuf::from("workspace"), "open-thread".to_owned())]
        );
        assert!(app.threads.active_operation.is_none());
    }

    #[tokio::test]
    async fn delete_failure_keeps_the_thread_listed_and_reports_the_error() {
        let thread = thread("delete-me", "workspace");
        let harness = FailingHarness {
            failure: Failure::Delete,
            inner: TestHarness {
                listed_threads: Some(vec![thread.clone()]),
                ..TestHarness::default()
            },
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        assert!(app.refresh_threads(&harness).await.updated);

        let error = app.delete_thread(&thread, &harness).await.unwrap_err();

        assert_eq!(app.threads.items, [thread]);
        assert_eq!(error.to_string(), "delete failed");
        assert!(app.threads.active_operation.is_none());
    }

    #[tokio::test]
    async fn multi_harness_routes_create_open_prompt_delete_and_partial_refresh() {
        use std::sync::Arc;
        use t2code_harness::HarnessRegistry;

        let codex = Arc::new(TestHarness {
            harness_id: Some("codex"),
            harness_display_name: Some("Codex"),
            listed_threads: Some(vec![HarnessThread {
                id: "shared-id".to_owned(),
                harness_id: HarnessId::from("codex"),
                name: Some("Codex thread".to_owned()),
                preview: String::new(),
                working_dir: Some(PathBuf::from("workspace")),
                model: "gpt-5".to_owned(),
                reasoning_effort: "high".to_owned(),
            }]),
            created_thread: Some(HarnessThread {
                id: "codex-new".to_owned(),
                harness_id: HarnessId::from("codex"),
                name: None,
                preview: String::new(),
                working_dir: Some(PathBuf::from("workspace")),
                model: "gpt-5".to_owned(),
                reasoning_effort: "high".to_owned(),
            }),
            ..TestHarness::default()
        });
        let antigravity = Arc::new(TestHarness {
            harness_id: Some("antigravity"),
            harness_display_name: Some("Antigravity"),
            listed_threads: Some(vec![HarnessThread {
                id: "shared-id".to_owned(),
                harness_id: HarnessId::from("antigravity"),
                name: Some("Antigravity thread".to_owned()),
                preview: String::new(),
                working_dir: Some(PathBuf::from("workspace")),
                model: "gemini-3".to_owned(),
                reasoning_effort: "medium".to_owned(),
            }]),
            created_thread: Some(HarnessThread {
                id: "agy-new".to_owned(),
                harness_id: HarnessId::from("antigravity"),
                name: None,
                preview: String::new(),
                working_dir: Some(PathBuf::from("workspace")),
                model: "gemini-3".to_owned(),
                reasoning_effort: "medium".to_owned(),
            }),
            ..TestHarness::default()
        });
        let harnesses = HarnessRegistry::new(vec![codex.clone(), antigravity.clone()]);

        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        assert!(app.refresh_threads(&harnesses).await.updated);
        assert_eq!(app.threads.items.len(), 2);
        assert_eq!(app.threads.items[0].harness_id, "codex");
        assert_eq!(app.threads.items[1].harness_id, "antigravity");

        // Creating a thread with new_thread_harness_id = "antigravity" routes to Antigravity
        app.set_new_thread_harness(Some(HarnessId::from("antigravity")));
        app.create_thread(&harnesses).await.unwrap();
        assert_eq!(antigravity.created_working_dirs.lock().unwrap().len(), 1);
        assert!(codex.created_working_dirs.lock().unwrap().is_empty());

        // Submitting a prompt on that thread routes to Antigravity
        assert!(
            app.submit_prompt("hi agy".to_owned(), Vec::new(), &harnesses)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        assert_eq!(*antigravity.started_threads.lock().unwrap(), ["agy-new"]);
        assert!(codex.started_threads.lock().unwrap().is_empty());

        // Opening the Codex thread routes to Codex
        let codex_thread = app
            .threads
            .items
            .iter()
            .find(|t| t.harness_id == "codex")
            .unwrap()
            .clone();
        app.open_thread(codex_thread.clone(), &harnesses)
            .await
            .unwrap();
        assert_eq!(
            *codex.loaded_threads.lock().unwrap(),
            [(PathBuf::from("workspace"), "shared-id".to_owned())]
        );
        assert!(antigravity.loaded_threads.lock().unwrap().is_empty());

        // Deleting the Codex thread removes only the Codex thread (not Antigravity's colliding id)
        app.delete_thread(&codex_thread, &harnesses).await.unwrap();
        assert_eq!(
            *codex.deleted_threads.lock().unwrap(),
            [(PathBuf::from("workspace"), "shared-id".to_owned())]
        );
        assert!(antigravity.deleted_threads.lock().unwrap().is_empty());
        assert!(
            app.threads
                .items
                .iter()
                .any(|t| t.harness_id == "antigravity" && t.id == "shared-id")
        );

        // Partial refresh failure keeps threads from the failing harness and reports its error
        let outcome = app.apply_thread_refresh_results(vec![
            HarnessThreadListResult {
                harness_id: HarnessId::from("codex"),
                display_name: "Codex".to_owned(),
                result: Ok(vec![]),
            },
            HarnessThreadListResult {
                harness_id: HarnessId::from("antigravity"),
                display_name: "Antigravity".to_owned(),
                result: Err(anyhow::anyhow!("Authentication required")),
            },
        ]);
        assert!(outcome.updated);
        assert!(
            app.threads
                .items
                .iter()
                .any(|t| t.harness_id == "antigravity" && t.id == "shared-id")
        );
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap()
                .contains("Antigravity: Authentication required")
        );
    }

    #[test]
    fn thread_refresh_silently_ignores_not_installed_harnesses() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let outcome = app.apply_thread_refresh_results(vec![
            HarnessThreadListResult {
                harness_id: HarnessId::from("codex"),
                display_name: "Codex".to_owned(),
                result: Ok(vec![thread("codex-1", "workspace")]),
            },
            HarnessThreadListResult {
                harness_id: HarnessId::from("antigravity"),
                display_name: "Antigravity".to_owned(),
                result: Err(HarnessError::NotInstalled.into()),
            },
        ]);
        assert!(outcome.updated);
        assert_eq!(app.threads.items.len(), 1);
        assert!(outcome.error.is_none());
        assert!(app.threads.active_operation.is_none());
    }

    #[test]
    fn thread_refresh_reports_no_harnesses_installed_when_all_are_missing() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let outcome = app.apply_thread_refresh_results(vec![
            HarnessThreadListResult {
                harness_id: HarnessId::from("codex"),
                display_name: "Codex".to_owned(),
                result: Err(HarnessError::NotInstalled.into()),
            },
            HarnessThreadListResult {
                harness_id: HarnessId::from("antigravity"),
                display_name: "Antigravity".to_owned(),
                result: Err(HarnessError::NotInstalled.into()),
            },
        ]);
        assert!(!outcome.updated);
        assert_eq!(
            outcome.error.as_deref(),
            Some("Could not load threads: No harnesses installed")
        );
        assert!(app.threads.active_operation.is_none());
    }

    #[tokio::test]
    async fn thread_refresh_orders_by_status_priority_before_directory_grouping() {
        use t2code_harness::{ApprovalRequest, RunEvent, RunOutcome};

        let harness = TestHarness::default();
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());

        let other_dir_idle = thread("other-idle", "dir-other");
        let running_dir_idle = thread("running-dir-idle", "dir-running");
        let running_dir_running = thread("running-dir-running", "dir-running");
        let unread_dir_idle = thread("unread-dir-idle", "dir-unread");
        let unread_dir_unread = thread("unread-dir-unread", "dir-unread");
        let approval_dir_idle = thread("approval-dir-idle", "dir-approval");
        let approval_dir_running = thread("approval-dir-running", "dir-approval");
        let approval_dir_unread = thread("approval-dir-unread", "dir-approval");
        let approval_dir_waiting = thread("approval-dir-waiting", "dir-approval");

        for unread in [&unread_dir_unread, &approval_dir_unread] {
            app.conversation.open(unread.clone(), Vec::new());
            assert!(
                app.submit_prompt("work".to_owned(), Vec::new(), &harness)
                    .await
                    .unwrap()
                    .entry_id()
                    .is_some()
            );
            app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        }
        for running in [&running_dir_running, &approval_dir_running] {
            app.conversation.open(running.clone(), Vec::new());
            assert!(
                app.submit_prompt("work".to_owned(), Vec::new(), &harness)
                    .await
                    .unwrap()
                    .entry_id()
                    .is_some()
            );
        }
        app.conversation
            .open(approval_dir_waiting.clone(), Vec::new());
        assert!(
            app.submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "Run command".to_owned(),
        }));

        assert!(
            app.apply_thread_refresh_results(test_refresh_result(Ok(vec![
                other_dir_idle,
                running_dir_idle,
                running_dir_running,
                unread_dir_idle,
                unread_dir_unread,
                approval_dir_idle,
                approval_dir_running,
                approval_dir_unread,
                approval_dir_waiting,
            ])))
            .updated
        );

        let ids = app
            .threads
            .items
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "approval-dir-waiting",
                "approval-dir-unread",
                "approval-dir-running",
                "approval-dir-idle",
                "unread-dir-unread",
                "unread-dir-idle",
                "running-dir-running",
                "running-dir-idle",
                "other-idle",
            ]
        );
    }
}
