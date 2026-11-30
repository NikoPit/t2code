use anyhow::Result;
use std::path::PathBuf;

use super::App;
use t2code_harness::{Harness, HarnessThread};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadStatus {
    pub text: String,
    pub kind: StatusKind,
}

impl ThreadStatus {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Info,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Error,
        }
    }

    pub fn show_spinner(&self) -> bool {
        self.kind == StatusKind::Info
    }
}

#[derive(Default)]
pub struct Threads {
    pub items: Vec<HarnessThread>,
    pub status: Option<ThreadStatus>,
}

impl Threads {
    pub(super) fn new() -> Self {
        Self {
            status: Some(ThreadStatus::info("Loading threads")),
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
    pub async fn refresh_threads(&mut self, harness: &impl Harness) -> bool {
        self.threads.status = Some(ThreadStatus::info("Loading threads"));
        self.complete_thread_refresh(harness.list_threads(&self.working_dir).await)
    }

    pub fn complete_thread_refresh(&mut self, result: Result<Vec<HarnessThread>>) -> bool {
        match result {
            Ok(items) => {
                self.threads.items = group_threads_by_directory(items);
                self.threads.status = None;
                true
            }
            Err(error) => {
                self.threads.status = Some(ThreadStatus::error(format!(
                    "Could not load threads: {error:#}"
                )));
                false
            }
        }
    }

    pub async fn create_thread(&mut self, harness: &impl Harness) -> Result<()> {
        self.threads.status = Some(ThreadStatus::info("Creating thread"));
        match harness.create_thread(&self.working_dir).await {
            Ok(thread) => {
                self.conversation.open(thread, Vec::new());
                self.threads.status = None;
                Ok(())
            }
            Err(error) => {
                self.threads.status = Some(ThreadStatus::error(error.to_string()));
                Err(error)
            }
        }
    }

    pub async fn open_thread(
        &mut self,
        thread: HarnessThread,
        harness: &impl Harness,
    ) -> Result<()> {
        if self.conversation.focus_thread(&thread) {
            self.threads.status = None;
            return Ok(());
        }
        self.threads.status = Some(ThreadStatus::info("Loading conversation"));
        let working_dir = thread.working_dir.as_deref().unwrap_or(&self.working_dir);
        match harness.load_thread(working_dir, &thread.id).await {
            Ok(messages) => {
                self.conversation.open(thread, messages);
                self.threads.status = None;
                Ok(())
            }
            Err(error) => {
                self.threads.status = Some(ThreadStatus::error(error.to_string()));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use t2code_harness::test_support::{TestHarness, test_thread};
    use t2code_harness::{Harness, RunHandle, RunRequest, ThreadMessage};

    #[derive(Clone, Copy)]
    enum Failure {
        List,
        Create,
        Load,
    }

    struct FailingHarness {
        failure: Failure,
        inner: TestHarness,
    }

    #[async_trait]
    impl Harness for FailingHarness {
        fn id(&self) -> &'static str {
            "failing-test"
        }

        async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
            if matches!(self.failure, Failure::List) {
                anyhow::bail!("list failed");
            }
            self.inner.list_threads(working_dir).await
        }

        async fn create_thread(&self, working_dir: &Path) -> Result<HarnessThread> {
            if matches!(self.failure, Failure::Create) {
                anyhow::bail!("create failed");
            }
            self.inner.create_thread(working_dir).await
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

        async fn start(&self, request: RunRequest) -> Result<RunHandle> {
            self.inner.start(request).await
        }
    }

    fn thread(id: &str, working_dir: &str) -> HarnessThread {
        HarnessThread {
            id: id.to_owned(),
            name: None,
            preview: String::new(),
            working_dir: Some(PathBuf::from(working_dir)),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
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

    #[tokio::test]
    async fn thread_operation_failures_set_error_status_and_preserve_existing_state() {
        let mut app = App::new(PathBuf::from("workspace"));
        app.initialize(&TestHarness::default()).await;
        app.conversation.open(
            test_thread(),
            vec![ThreadMessage {
                id: "saved-message".to_owned(),
                content: t2code_harness::ThreadMessageContent::User {
                    text: "keep this".to_owned(),
                },
            }],
        );

        let create_harness = FailingHarness {
            failure: Failure::Create,
            inner: TestHarness::default(),
        };
        assert!(app.create_thread(&create_harness).await.is_err());
        let status = app.threads.status.as_ref().unwrap();
        assert_eq!(status.text, "create failed");
        assert_eq!(status.kind, StatusKind::Error);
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
        assert!(app.open_thread(other_thread, &load_harness).await.is_err());
        let status = app.threads.status.as_ref().unwrap();
        assert_eq!(status.text, "load failed");
        assert_eq!(status.kind, StatusKind::Error);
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
        assert!(!app.refresh_threads(&list_harness).await);
        let status = app.threads.status.as_ref().unwrap();
        assert_eq!(status.text, "Could not load threads: list failed");
        assert_eq!(status.kind, StatusKind::Error);
        assert_eq!(app.threads.items, vec![test_thread()]);
    }
}
