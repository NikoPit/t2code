use std::{
    cmp::Reverse,
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::conversation::ThreadSession;
use anyhow::{Context, Result};
use futures_util::future::join_all;
use t2code_harness::{
    Capabilities, Harness, HarnessError, HarnessEvent, HarnessId, HarnessSet, HarnessThread,
    LoadedThread, SessionHandle,
};

/// Result of loading a thread and, when a turn is already running, attaching its session.
pub enum OpenedThread {
    /// No turn is running; the conversation stays disconnected until the user sends a prompt.
    Disconnected(LoadedThread),
    /// A turn is already running on the backend and its session has been attached.
    InTurn {
        loaded: LoadedThread,
        session: SessionHandle,
    },
}

/// Checks the session opted into forking before the app offers or attempts a fork,
/// the same query-before-acting idiom as [`Harness::subscribe`].
fn require_forking(capabilities: Capabilities, harness: &dyn Harness) -> Result<()> {
    if !capabilities.forking {
        anyhow::bail!("{} does not support forking", harness.display_name());
    }
    Ok(())
}

/// Loads a thread's history and immediately opens a session when the backend reports an active turn.
pub async fn load_thread_for_open(
    working_dir: &Path,
    thread: &HarnessThread,
    harnesses: &(impl HarnessSet + ?Sized),
) -> Result<OpenedThread> {
    let harness = harnesses.resolve_harness(Some(&thread.harness_id))?;
    let loaded = harness.load_thread(working_dir, &thread.id).await?;
    if loaded.active_turn {
        let session = harness.open_session(working_dir, &thread.id).await?;
        Ok(OpenedThread::InTurn { loaded, session })
    } else {
        Ok(OpenedThread::Disconnected(loaded))
    }
}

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
    Archiving,
}

impl ThreadOperation {
    pub fn label(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Loading => "Loading threads".into(),
            Self::Creating => "Creating thread".into(),
            Self::Opening { title } => format!("Opening {title}").into(),
            Self::Archiving => "Archiving thread".into(),
        }
    }
}

#[derive(Default)]
pub struct Threads {
    /// Newest activity first. The UI groups threads by source directory.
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
        self.items.sort_by_key(|thread| Reverse(thread.updated_at));
    }

    pub(super) fn record_activity(&mut self, session: &mut ThreadSession) {
        let Some(thread) = &mut session.current_thread else {
            return;
        };
        thread.updated_at = thread.updated_at.max(Some(std::time::SystemTime::now()));
        if let Some(existing) = self.items.iter_mut().find(|item| item.same_thread(thread)) {
            existing.clone_from(thread);
        } else {
            self.upsert_session_thread(session);
        }
    }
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

impl crate::App {
    /// Records the loading operation before a caller starts listing threads.
    pub fn mark_threads_loading(&mut self) {
        self.threads.active_operation = Some(ThreadOperation::Loading);
    }

    /// Clears the loading state without applying a thread list result.
    pub fn finish_threads_loading(&mut self) {
        if matches!(
            self.threads.active_operation,
            Some(ThreadOperation::Loading)
        ) {
            self.threads.active_operation = None;
        }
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
                // A listing can predate local messages or omit the timestamp.
                thread.updated_at = thread.updated_at.max(current.updated_at);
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
        pending.sort_by_key(|(session_id, _)| Reverse(*session_id));
        let mut threads = pending
            .into_iter()
            .map(|(_, thread)| thread)
            .chain(items)
            .collect::<Vec<_>>();
        threads.sort_by_key(|thread| Reverse(thread.updated_at));
        self.threads.items = threads;
    }

    pub fn open_created_thread(&mut self, thread: HarnessThread) {
        self.conversation
            .open(thread, t2code_harness::LoadedThread::default());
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
        let permission_mode = self.config.permission_mode;
        let harness = harnesses.resolve_harness(self.new_thread_model.harness_id());
        let use_worktree = self.worktree_mode() == crate::WorktreeMode::On;
        async move {
            let harness = harness?;
            if !use_worktree {
                let mut thread = harness
                    .create_thread(&working_dir, &settings, permission_mode)
                    .await?;
                if thread.harness_id.is_empty() {
                    thread.harness_id = HarnessId::from(harness.id());
                }
                return Ok(thread);
            }
            let working_dir = crate::worktrees::create(working_dir).await?;
            let mut thread = harness
                .create_thread(&working_dir, &settings, permission_mode)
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
                title: thread.title().to_owned(),
            });
            false
        }
    }

    /// Applies a history request result and opens the conversation on success.
    pub fn apply_thread_open_result(
        &mut self,
        thread: HarnessThread,
        result: Result<OpenedThread>,
    ) -> Result<()> {
        self.threads.active_operation = None;
        match result {
            Ok(OpenedThread::Disconnected(loaded)) => {
                self.open_loaded_thread(thread, loaded);
                Ok(())
            }
            Ok(OpenedThread::InTurn {
                loaded,
                session: handle,
            }) => {
                self.open_loaded_thread(thread, loaded);
                if let Some(session) = self.conversation.focused_session_mut()
                    && !session.has_active_turn()
                {
                    session.attach_active_turn(handle);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Applies a server-pushed harness event to the thread list and any matching open session.
    pub fn apply_harness_event(&mut self, event: HarnessEvent) {
        match event {
            HarnessEvent::ThreadUpdated(mut thread) => {
                for (_, session) in self.conversation.sessions_mut() {
                    let Some(current) = &session.current_thread else {
                        continue;
                    };
                    if !session.matches_thread(&thread) || current.id != thread.id {
                        continue;
                    }
                    thread.updated_at = thread.updated_at.max(current.updated_at);
                    if thread.preview.trim().is_empty() {
                        thread.preview.clone_from(&current.preview);
                    }
                    if thread.model == "unknown" && current.model != "unknown" {
                        thread.model.clone_from(&current.model);
                    }
                    if thread.reasoning_effort == "default" && current.reasoning_effort != "default"
                    {
                        thread
                            .reasoning_effort
                            .clone_from(&current.reasoning_effort);
                    }
                    session.current_thread = Some(thread.clone());
                    session.pending_listing = false;
                }
                if let Some(existing) = self
                    .threads
                    .items
                    .iter_mut()
                    .find(|item| item.same_thread(&thread))
                {
                    *existing = thread;
                } else {
                    self.threads.items.insert(0, thread);
                }
                self.threads
                    .items
                    .sort_by_key(|item| Reverse(item.updated_at));
            }
            HarnessEvent::ThreadRemoved {
                harness_id,
                thread_id,
            } => {
                self.threads
                    .items
                    .retain(|item| !(item.harness_id == harness_id && item.id == thread_id));
            }
        }
    }

    pub async fn archive_thread(
        &mut self,
        thread: &HarnessThread,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Result<()> {
        let thread = self.prepare_thread_archive(thread).await;
        let working_dir = thread
            .working_dir
            .clone()
            .unwrap_or_else(|| self.working_dir.clone());
        let result = match harnesses.resolve_harness(Some(&thread.harness_id)) {
            Ok(harness) => harness.archive_thread(&working_dir, &thread.id).await,
            Err(error) => Err(error),
        };
        self.apply_thread_archive_result(&thread, result)
    }

    /// Stops the open session and returns the current thread record for archiving.
    pub async fn prepare_thread_archive(&mut self, thread: &HarnessThread) -> HarnessThread {
        self.threads.active_operation = Some(ThreadOperation::Archiving);
        let Some(session_id) = self.conversation.session_id_for_thread(thread) else {
            return thread.clone();
        };
        if let Some(session) = self.conversation.session_mut(session_id)
            && session.has_active_turn()
            && let Some(handle) = session.session.handle()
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
        let current_thread = if let Some(session) = self.conversation.session_mut(session_id) {
            session.close_session().await;
            session.current_thread.clone()
        } else {
            None
        };
        self.conversation.remove_session(session_id);
        current_thread.unwrap_or_else(|| thread.clone())
    }

    /// Applies a harness archive result to the thread list and active operation.
    pub fn apply_thread_archive_result(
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
        let result = load_thread_for_open(working_dir, &thread, harnesses).await;
        self.apply_thread_open_result(thread, result)
    }

    /// Forks the focused thread and opens the resulting conversation.
    pub async fn fork_focused_thread(
        &mut self,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> Result<()> {
        let source_session_id = self
            .conversation
            .focused_id()
            .context("no conversation is focused")?;
        let source_session = self
            .conversation
            .session(source_session_id)
            .context("focused conversation is unavailable")?;
        let source_thread = source_session
            .current_thread
            .clone()
            .context("focused conversation has no thread")?;
        let model_settings = source_session.model_settings.clone();
        let permission_mode = source_session.permission_mode;
        let working_dir = source_thread
            .working_dir
            .clone()
            .unwrap_or_else(|| self.working_dir.clone());
        let harness = harnesses.resolve_harness(Some(&source_thread.harness_id))?;

        // Fork through the session this conversation already has open. A thread that is only
        // open is attached just for the fork, so every backend forks a session it holds.
        let thread_id = match self
            .conversation
            .session(source_session_id)
            .and_then(|session| session.session.handle())
        {
            Some(handle) => {
                require_forking(handle.capabilities(), harness)?;
                handle.fork().await?
            }
            None => {
                let handle = harness
                    .open_session(&working_dir, &source_thread.id)
                    .await?;
                let forked = match require_forking(handle.capabilities(), harness) {
                    Ok(()) => handle.fork().await,
                    Err(error) => Err(error),
                };
                handle.close().await;
                forked?
            }
        };
        let loaded_thread = harness.load_thread(&working_dir, &thread_id).await?;

        let mut forked_thread = source_thread;
        forked_thread.id = thread_id;
        forked_thread.updated_at = Some(std::time::SystemTime::now());
        forked_thread.name = Some(format!("{} (fork)", forked_thread.title()));

        self.conversation.open(forked_thread, loaded_thread);
        if let Some(session) = self.conversation.focused_session_mut() {
            session.model_settings = model_settings;
            session.permission_mode = permission_mode;
        }
        if let Some(session) = self.conversation.focused_session() {
            self.threads.upsert_session_thread(session);
        }
        Ok(())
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
    use t2code_harness::{SessionHandle, ThreadMessage};

    #[derive(Clone, Copy)]
    enum Failure {
        List,
        Create,
        Archive,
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
            permission_mode: t2code_harness::PermissionMode,
        ) -> Result<HarnessThread> {
            if matches!(self.failure, Failure::Create) {
                anyhow::bail!("create failed");
            }
            self.inner
                .create_thread(working_dir, settings, permission_mode)
                .await
        }

        async fn archive_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()> {
            if matches!(self.failure, Failure::Archive) {
                anyhow::bail!("archive failed");
            }
            self.inner.archive_thread(working_dir, thread_id).await
        }

        async fn load_thread(
            &self,
            working_dir: &Path,
            thread_id: &str,
        ) -> Result<t2code_harness::LoadedThread> {
            if matches!(self.failure, Failure::Load) {
                anyhow::bail!("load failed");
            }
            self.inner.load_thread(working_dir, thread_id).await
        }

        async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle> {
            self.inner.open_session(working_dir, thread_id).await
        }

        async fn shutdown(&self) {
            self.inner.shutdown().await
        }
    }

    fn thread(id: &str, working_dir: &str) -> HarnessThread {
        HarnessThread {
            id: id.to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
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
    async fn created_threads_run_in_their_worktrees_and_keep_them_after_archiving() {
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
        app.archive_thread(&thread, &harness).await.unwrap();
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

    #[tokio::test]
    async fn forking_uses_the_open_session_and_keeps_it_connected() {
        let harness = TestHarness::default();
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.create_thread(&harness).await.unwrap();
        let source = app.threads.items[0].clone();
        assert!(
            app.submit_prompt("work".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );

        app.fork_focused_thread(&harness).await.unwrap();

        assert_eq!(
            harness.session_forks.lock().unwrap().as_slice(),
            std::slice::from_ref(&source.id)
        );
        assert!(harness.closed_sessions.lock().unwrap().is_empty());
        let forked = app
            .conversation
            .focused_session()
            .and_then(|session| session.current_thread.clone())
            .expect("the fork is focused");
        assert_eq!(forked.id, format!("{}-fork", source.id));
        let source_session = app
            .conversation
            .sessions
            .values()
            .find(|session| session.matches_thread(&source))
            .expect("the source conversation stays open");
        assert!(source_session.session.is_connected());
    }

    #[tokio::test]
    async fn forking_a_thread_without_an_open_session_attaches_it_for_the_fork() {
        let harness = TestHarness::default();
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.create_thread(&harness).await.unwrap();
        let source = app.threads.items[0].clone();

        app.fork_focused_thread(&harness).await.unwrap();

        assert_eq!(
            harness.session_forks.lock().unwrap().as_slice(),
            std::slice::from_ref(&source.id)
        );
        assert_eq!(
            harness.closed_sessions.lock().unwrap().as_slice(),
            std::slice::from_ref(&source.id)
        );
        let forked = app
            .conversation
            .focused_session()
            .and_then(|session| session.current_thread.clone())
            .expect("the fork is focused");
        assert_eq!(forked.id, format!("{}-fork", source.id));
    }

    #[tokio::test]
    async fn forking_without_backend_support_reports_a_clear_error() {
        let harness = TestHarness {
            session_capabilities: Some(Capabilities {
                steering: false,
                forking: false,
            }),
            ..TestHarness::default()
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.create_thread(&harness).await.unwrap();

        let error = app.fork_focused_thread(&harness).await.unwrap_err();

        assert!(error.to_string().contains("does not support forking"));
        assert!(harness.session_forks.lock().unwrap().is_empty());
        // The session attached just for the fork is closed again without forking.
        assert_eq!(
            harness.closed_sessions.lock().unwrap().as_slice(),
            std::slice::from_ref(&app.threads.items[0].id)
        );
    }

    #[tokio::test]
    async fn forking_an_open_session_without_support_reports_a_clear_error() {
        let harness = TestHarness::default();
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.create_thread(&harness).await.unwrap();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            let (_event_tx, event_rx) = tokio::sync::mpsc::channel(1);
            let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            session.session = crate::conversation::SessionState::Idle(SessionHandle::new(
                event_rx,
                cmd_tx,
                tokio_util::sync::CancellationToken::new(),
            ));
        }

        let error = app.fork_focused_thread(&harness).await.unwrap_err();

        assert!(error.to_string().contains("does not support forking"));
        assert!(harness.session_forks.lock().unwrap().is_empty());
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
    fn activity_updates_keep_the_thread_in_its_existing_position() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let older = thread("older", "workspace");
        let focused = thread("focused", "workspace");
        let newer = thread("newer", "workspace");
        app.conversation
            .open(focused.clone(), t2code_harness::LoadedThread::default());
        app.threads.items = vec![newer.clone(), focused.clone(), older.clone()];
        let session_id = app.conversation.focused_id().unwrap();

        app.apply_session_run_update(
            session_id,
            Some(t2code_harness::RunEvent::AssistantMessage {
                item_id: "reply".into(),
                text: "Done".to_owned(),
            }),
        );

        assert_eq!(
            app.threads
                .items
                .iter()
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>(),
            ["newer", "focused", "older"]
        );
        assert!(app.threads.items[1].updated_at > focused.updated_at);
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
        app.conversation.open(
            other_directory.clone(),
            t2code_harness::LoadedThread::default(),
        );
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
        let expected = vec![third, second, first];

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
            t2code_harness::LoadedThread {
                messages: vec![ThreadMessage {
                    id: "saved-message".into(),
                    content: t2code_harness::ThreadMessageContent::User {
                        text: "keep this".to_owned(),
                        images: Vec::new(),
                    },
                }],
                ..Default::default()
            },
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
    async fn archiving_a_thread_removes_it_after_backend_success() {
        let thread = thread("archive-me", "workspace");
        let harness = TestHarness {
            listed_threads: Some(vec![thread.clone()]),
            ..TestHarness::default()
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        assert!(app.refresh_threads(&harness).await.updated);

        app.archive_thread(&thread, &harness).await.unwrap();

        assert!(app.threads.items.is_empty());
        assert_eq!(
            &*harness.archived_threads.lock().unwrap(),
            &[(PathBuf::from("workspace"), "archive-me".to_owned())]
        );
        assert!(app.refresh_threads(&harness).await.updated);
        assert!(app.threads.items.is_empty());
    }

    #[tokio::test]
    async fn archiving_an_open_thread_shuts_down_the_session_first() {
        let thread = thread("open-thread", "workspace");
        let harness = TestHarness {
            listed_threads: Some(vec![thread.clone()]),
            ..TestHarness::default()
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.refresh_threads(&harness).await;
        app.open_thread(thread.clone(), &harness).await.unwrap();

        app.archive_thread(&thread, &harness).await.unwrap();

        assert!(!app.conversation.is_thread_open(&thread));
        assert_eq!(
            &*harness.archived_threads.lock().unwrap(),
            &[(PathBuf::from("workspace"), "open-thread".to_owned())]
        );
        assert!(app.threads.active_operation.is_none());
    }

    #[tokio::test]
    async fn archive_failure_keeps_the_thread_listed_and_reports_the_error() {
        let thread = thread("archive-me", "workspace");
        let harness = FailingHarness {
            failure: Failure::Archive,
            inner: TestHarness {
                listed_threads: Some(vec![thread.clone()]),
                ..TestHarness::default()
            },
        };
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        assert!(app.refresh_threads(&harness).await.updated);

        let error = app.archive_thread(&thread, &harness).await.unwrap_err();

        assert_eq!(app.threads.items, [thread]);
        assert_eq!(error.to_string(), "archive failed");
        assert!(app.threads.active_operation.is_none());
    }

    #[tokio::test]
    async fn multi_harness_routes_create_open_prompt_archive_and_partial_refresh() {
        use std::sync::Arc;
        use t2code_harness::HarnessRegistry;

        let codex = Arc::new(TestHarness {
            harness_id: Some("codex"),
            harness_display_name: Some("Codex"),
            listed_threads: Some(vec![HarnessThread {
                id: "shared-id".to_owned(),
                harness_id: HarnessId::from("codex"),
                updated_at: None,
                name: Some("Codex thread".to_owned()),
                preview: String::new(),
                working_dir: Some(PathBuf::from("workspace")),
                model: "gpt-5".to_owned(),
                reasoning_effort: "high".to_owned(),
            }]),
            created_thread: Some(HarnessThread {
                id: "codex-new".to_owned(),
                harness_id: HarnessId::from("codex"),
                updated_at: None,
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
                updated_at: None,
                name: Some("Antigravity thread".to_owned()),
                preview: String::new(),
                working_dir: Some(PathBuf::from("workspace")),
                model: "gemini-3".to_owned(),
                reasoning_effort: "medium".to_owned(),
            }]),
            created_thread: Some(HarnessThread {
                id: "agy-new".to_owned(),
                harness_id: HarnessId::from("antigravity"),
                updated_at: None,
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

        // Archiving the Codex thread removes only the Codex thread (not Antigravity's colliding id)
        app.archive_thread(&codex_thread, &harnesses).await.unwrap();
        assert_eq!(
            *codex.archived_threads.lock().unwrap(),
            [(PathBuf::from("workspace"), "shared-id".to_owned())]
        );
        assert!(antigravity.archived_threads.lock().unwrap().is_empty());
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

    #[test]
    fn refresh_merges_harnesses_by_activity_and_keeps_ties_in_listing_order() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let dated = |id, seconds| HarnessThread {
            updated_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(seconds)),
            ..thread(id, "workspace")
        };
        let mut results = test_refresh_result(Ok(vec![
            thread("unknown", "workspace"),
            dated("old", 1),
            dated("first", 2),
        ]));
        results.push(HarnessThreadListResult {
            harness_id: "other".into(),
            display_name: "Other".to_owned(),
            result: Ok(vec![
                HarnessThread {
                    harness_id: "other".into(),
                    ..dated("new", 3)
                },
                HarnessThread {
                    harness_id: "other".into(),
                    ..dated("second", 2)
                },
            ]),
        });
        app.apply_thread_refresh_results(results);
        let ids = app
            .threads
            .items
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["new", "first", "second", "old", "unknown"]);
    }

    #[tokio::test]
    async fn local_prompt_stays_recent_after_a_stale_refresh() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let recent = HarnessThread {
            updated_at: Some(std::time::UNIX_EPOCH),
            ..thread("recent", "workspace")
        };
        let old = thread("old", "workspace");
        let listing = || test_refresh_result(Ok(vec![recent.clone(), old.clone()]));
        app.apply_thread_refresh_results(listing());
        app.open_loaded_thread(old.clone(), t2code_harness::LoadedThread::default());
        assert_eq!(app.threads.items[0].id, "recent");
        app.submit_prompt("work".to_owned(), Vec::new(), &TestHarness::default())
            .await
            .unwrap();
        assert_eq!(app.threads.items[0].id, "recent");
        assert_eq!(app.threads.items[1].id, "old");
        app.apply_thread_refresh_results(listing());
        assert_eq!(app.threads.items[0].id, "old");
    }

    #[tokio::test]
    async fn create_thread_propagates_permission_mode_from_config() {
        let default_harness = TestHarness::default();
        let mut default_app = App::new(PathBuf::from("workspace"), crate::Config::default());
        default_app.create_thread(&default_harness).await.unwrap();
        assert_eq!(
            *default_harness.created_permission_modes.lock().unwrap(),
            vec![t2code_harness::PermissionMode::Auto]
        );
        assert_eq!(
            default_app.focused_permission_mode(),
            t2code_harness::PermissionMode::Auto
        );

        let full_access_harness = TestHarness::default();
        let mut full_access_app = App::new(
            PathBuf::from("workspace"),
            crate::Config {
                permission_mode: t2code_harness::PermissionMode::FullAccess,
                ..crate::Config::default()
            },
        );
        full_access_app
            .create_thread(&full_access_harness)
            .await
            .unwrap();
        assert_eq!(
            *full_access_harness.created_permission_modes.lock().unwrap(),
            vec![t2code_harness::PermissionMode::FullAccess]
        );
        assert_eq!(
            full_access_app.focused_permission_mode(),
            t2code_harness::PermissionMode::FullAccess
        );
    }

    #[tokio::test]
    async fn opening_a_thread_with_active_turn_attaches_session_and_receives_live_events() {
        use crate::conversation::SessionState;
        use t2code_harness::{AgentStatus, RunEvent, RunOutcome};

        let harness = TestHarness {
            loaded_thread_active_turn: true,
            ..Default::default()
        };
        let working_dir = PathBuf::from("workspace/active");
        let mut target = test_thread();
        target.working_dir = Some(working_dir.clone());

        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        app.open_thread(target.clone(), &harness).await.unwrap();

        assert_eq!(
            &*harness.opened_sessions.lock().unwrap(),
            &[(working_dir, target.id.clone())]
        );
        let session = app.conversation.focused_session().expect("thread is open");
        assert!(matches!(session.session, SessionState::InTurn(_)));
        assert_eq!(session.status, Some(AgentStatus::Working));

        let tx = harness
            .session_event_tx
            .lock()
            .unwrap()
            .clone()
            .expect("session event sender");
        tx.send(RunEvent::AssistantTextDelta {
            item_id: "live-1".into(),
            delta: "Streaming response".to_owned(),
        })
        .await
        .unwrap();
        tx.send(RunEvent::Finished(RunOutcome::Succeeded))
            .await
            .unwrap();

        let first = app.next_run_event().await.expect("live delta event");
        app.apply_session_run_update(first.session_id, first.event);
        let second = app.next_run_event().await.expect("finished event");
        app.apply_session_run_update(second.session_id, second.event);

        let session = app.conversation.focused_session().expect("thread is open");
        assert!(!session.has_active_turn());
        assert!(session.session.is_connected());
        assert_eq!(
            session.transcript.last().unwrap().primary_text(),
            "Streaming response"
        );
    }

    #[test]
    fn apply_harness_event_upserts_and_removes_threads() {
        let mut app = App::new(PathBuf::from("workspace"), crate::Config::default());
        let dated = |id, name: &str, seconds| HarnessThread {
            updated_at: Some(std::time::UNIX_EPOCH + Duration::from_secs(seconds)),
            name: Some(name.to_owned()),
            ..thread(id, "workspace")
        };

        let existing = dated("thread-1", "Original", 10);
        app.apply_thread_refresh_results(test_refresh_result(Ok(vec![existing.clone()])));
        app.open_loaded_thread(existing, LoadedThread::default());

        // Insert a newer thread.
        app.apply_harness_event(HarnessEvent::ThreadUpdated(dated("thread-2", "Newer", 20)));
        assert_eq!(
            app.threads
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["thread-2", "thread-1"]
        );

        // Update the existing thread with a newer timestamp and title; sort order and open session
        // metadata should both update.
        app.apply_harness_event(HarnessEvent::ThreadUpdated(dated(
            "thread-1", "Renamed", 30,
        )));
        assert_eq!(
            app.threads
                .items
                .iter()
                .map(|item| (item.id.as_str(), item.title()))
                .collect::<Vec<_>>(),
            [("thread-1", "Renamed"), ("thread-2", "Newer")]
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .and_then(|session| session.current_thread.as_ref())
                .map(HarnessThread::title),
            Some("Renamed")
        );

        // Remove thread-2.
        app.apply_harness_event(HarnessEvent::ThreadRemoved {
            harness_id: HarnessId::from("test"),
            thread_id: "thread-2".to_owned(),
        });
        assert_eq!(
            app.threads
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["thread-1"]
        );
    }
}
