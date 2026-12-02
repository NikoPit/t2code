use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use super::{Harness, HarnessThread, RunHandle, RunRequest, ThreadMessage, ThreadMessageContent};

#[derive(Default)]
pub struct TestHarness {
    pub started_threads: Mutex<Vec<Option<String>>>,
    pub started_prompts: Mutex<Vec<String>>,
    pub started_working_dirs: Mutex<Vec<std::path::PathBuf>>,
    pub started_settings: Mutex<Vec<super::ModelSettings>>,
    pub create_requests: Mutex<Vec<std::path::PathBuf>>,
    pub loaded_threads: Mutex<Vec<(std::path::PathBuf, String)>>,
    pub deleted_threads: Mutex<Vec<(std::path::PathBuf, String)>>,
    pub listed_threads: Option<Vec<HarnessThread>>,
    pub created_thread: Option<HarnessThread>,
    pub list_gate: Option<Arc<Semaphore>>,
    pub model_catalog: Option<super::ModelCatalog>,
}

pub fn test_thread() -> HarnessThread {
    HarnessThread {
        id: "thread-1".to_owned(),
        name: Some("Test thread".to_owned()),
        preview: "First prompt".to_owned(),
        working_dir: Some(std::env::temp_dir()),
        model: "unknown".to_owned(),
        reasoning_effort: "default".to_owned(),
    }
}

pub fn test_model() -> super::HarnessModel {
    super::HarnessModel {
        id: "model-1".to_owned(),
        name: "Model One".to_owned(),
        description: "A test model".to_owned(),
        reasoning_levels: ["low", "high"]
            .into_iter()
            .map(|level| super::ReasoningLevel {
                id: level.to_owned(),
                description: format!("{level} reasoning"),
            })
            .collect(),
        default_reasoning_level: Some("low".to_owned()),
        is_default: true,
    }
}

#[async_trait]
impl Harness for TestHarness {
    fn id(&self) -> &'static str {
        "test"
    }

    fn display_name(&self) -> &'static str {
        "Test"
    }

    async fn list_models(&self, _: &std::path::Path) -> Result<super::ModelCatalog> {
        Ok(self.model_catalog.clone().unwrap_or_default())
    }

    async fn list_threads(&self, _: &std::path::Path) -> Result<Vec<HarnessThread>> {
        if let Some(gate) = &self.list_gate {
            gate.acquire().await?.forget();
        }
        let deleted = self.deleted_threads.lock().unwrap();
        Ok(self
            .listed_threads
            .clone()
            .unwrap_or_else(|| vec![test_thread()])
            .into_iter()
            .filter(|thread| {
                !deleted.iter().any(|(working_dir, thread_id)| {
                    thread.id == *thread_id && thread.working_dir.as_ref() == Some(working_dir)
                })
            })
            .collect())
    }

    async fn create_thread(&self, working_dir: &std::path::Path) -> Result<HarnessThread> {
        self.create_requests
            .lock()
            .unwrap()
            .push(working_dir.to_owned());
        Ok(self.created_thread.clone().unwrap_or_else(test_thread))
    }

    async fn delete_thread(&self, working_dir: &std::path::Path, thread_id: &str) -> Result<()> {
        self.deleted_threads
            .lock()
            .unwrap()
            .push((working_dir.to_owned(), thread_id.to_owned()));
        Ok(())
    }

    async fn load_thread(
        &self,
        working_dir: &std::path::Path,
        thread_id: &str,
    ) -> Result<Vec<ThreadMessage>> {
        self.loaded_threads
            .lock()
            .unwrap()
            .push((working_dir.to_owned(), thread_id.to_owned()));
        Ok(vec![ThreadMessage {
            id: "saved-user-1".to_owned(),
            content: ThreadMessageContent::User {
                text: "Saved prompt".to_owned(),
            },
        }])
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        self.started_settings
            .lock()
            .unwrap()
            .push(request.settings.clone());
        self.started_threads
            .lock()
            .unwrap()
            .push(request.thread_id.clone());
        self.started_prompts
            .lock()
            .unwrap()
            .push(request.prompt.clone());
        self.started_working_dirs
            .lock()
            .unwrap()
            .push(request.working_dir.clone());
        let (event_sender, events) = mpsc::channel(1);
        if request.thread_id.is_none() {
            let mut thread = self.created_thread.clone().unwrap_or_else(test_thread);
            thread.preview = request.prompt.lines().next().unwrap_or_default().to_owned();
            thread.working_dir = Some(request.working_dir);
            event_sender
                .send(super::RunEvent::ThreadCreated(thread))
                .await?;
        }
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        Ok(RunHandle::new(
            events,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ))
    }
}
