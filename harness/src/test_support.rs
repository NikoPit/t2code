use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use super::{
    Capabilities, Harness, HarnessEvent, HarnessId, HarnessModel, HarnessThread, LoadedThread,
    ModelCatalog, ModelSettings, PermissionMode, ReasoningEffort, RunEvent, SessionCommand,
    SessionHandle, ThreadMessage, ThreadMessageContent,
};

#[derive(Default)]
pub struct TestHarness {
    pub harness_id: Option<&'static str>,
    pub harness_display_name: Option<&'static str>,
    pub started_threads: Arc<Mutex<Vec<String>>>,
    pub started_prompts: Arc<Mutex<Vec<String>>>,
    pub started_working_dirs: Arc<Mutex<Vec<std::path::PathBuf>>>,
    pub created_working_dirs: Mutex<Vec<std::path::PathBuf>>,
    pub created_settings: Mutex<Vec<ModelSettings>>,
    pub created_permission_modes: Mutex<Vec<PermissionMode>>,
    pub started_settings: Arc<Mutex<Vec<ModelSettings>>>,
    pub started_permission_modes: Arc<Mutex<Vec<PermissionMode>>>,
    pub model_catalog: Option<ModelCatalog>,
    pub loaded_threads: Mutex<Vec<(std::path::PathBuf, String)>>,
    pub loaded_thread_active_turn: bool,
    pub opened_sessions: Arc<Mutex<Vec<(std::path::PathBuf, String)>>>,
    pub session_event_tx: Arc<Mutex<Option<mpsc::Sender<RunEvent>>>>,
    pub event_rx: Mutex<Option<mpsc::Receiver<HarnessEvent>>>,
    pub archived_threads: Mutex<Vec<(std::path::PathBuf, String)>>,
    pub session_forks: Arc<Mutex<Vec<String>>>,
    /// Capabilities session handles opt into. Defaults to forking without steering,
    /// matching what this harness's session task handles.
    pub session_capabilities: Option<Capabilities>,
    pub closed_sessions: Arc<Mutex<Vec<String>>>,
    pub shutdown_calls: Arc<AtomicUsize>,
    pub listed_threads: Option<Vec<HarnessThread>>,
    pub created_thread: Option<HarnessThread>,
    pub list_gate: Option<Arc<Semaphore>>,
}

impl TestHarness {
    #[must_use]
    pub fn with_identity(id: &'static str, display_name: &'static str) -> Self {
        Self {
            harness_id: Some(id),
            harness_display_name: Some(display_name),
            ..Self::default()
        }
    }
}

pub fn test_thread() -> HarnessThread {
    HarnessThread {
        id: "thread-1".to_owned(),
        harness_id: HarnessId::from("test"),
        updated_at: None,
        name: Some("Test thread".to_owned()),
        preview: "First prompt".to_owned(),
        working_dir: Some(std::env::temp_dir()),
        model: "unknown".to_owned(),
        reasoning_effort: "default".to_owned(),
    }
}

#[async_trait]
impl Harness for TestHarness {
    fn id(&self) -> &'static str {
        self.harness_id.unwrap_or("test")
    }

    fn display_name(&self) -> &'static str {
        self.harness_display_name.unwrap_or("Test")
    }

    async fn list_threads(&self, _: &std::path::Path) -> Result<Vec<HarnessThread>> {
        if let Some(gate) = &self.list_gate {
            gate.acquire().await?.forget();
        }
        let archived = self.archived_threads.lock().unwrap();
        let default_thread = || HarnessThread {
            harness_id: HarnessId::from(self.id()),
            ..test_thread()
        };
        Ok(self
            .listed_threads
            .clone()
            .unwrap_or_else(|| vec![default_thread()])
            .into_iter()
            .map(|mut thread| {
                if thread.harness_id.is_empty() {
                    thread.harness_id = HarnessId::from(self.id());
                }
                thread
            })
            .filter(|thread| {
                !archived.iter().any(|(working_dir, thread_id)| {
                    thread.id == *thread_id && thread.working_dir.as_ref() == Some(working_dir)
                })
            })
            .collect())
    }

    async fn list_models(&self, _: &std::path::Path) -> Result<ModelCatalog> {
        Ok(self.model_catalog.clone().unwrap_or_else(|| ModelCatalog {
            models: vec![HarnessModel {
                id: "test-model".to_owned(),
                display_name: "Test model".to_owned(),
                reasoning_efforts: ["low", "high"]
                    .into_iter()
                    .map(|effort| ReasoningEffort {
                        effort: effort.to_owned(),
                        description: format!("{effort} reasoning"),
                    })
                    .collect(),
                default_reasoning_effort: "low".to_owned(),
            }],
            default_settings: ModelSettings {
                model: Some("test-model".to_owned()),
                reasoning_effort: Some("low".to_owned()),
            },
        }))
    }

    async fn create_thread(
        &self,
        working_dir: &std::path::Path,
        settings: &ModelSettings,
        permission_mode: PermissionMode,
    ) -> Result<HarnessThread> {
        self.created_settings.lock().unwrap().push(settings.clone());
        self.created_permission_modes
            .lock()
            .unwrap()
            .push(permission_mode);
        self.created_working_dirs
            .lock()
            .unwrap()
            .push(working_dir.to_owned());
        let mut thread = self
            .created_thread
            .clone()
            .unwrap_or_else(|| HarnessThread {
                harness_id: HarnessId::from(self.id()),
                ..test_thread()
            });
        if thread.harness_id.is_empty() {
            thread.harness_id = HarnessId::from(self.id());
        }
        Ok(thread)
    }

    async fn archive_thread(&self, working_dir: &std::path::Path, thread_id: &str) -> Result<()> {
        self.archived_threads
            .lock()
            .unwrap()
            .push((working_dir.to_owned(), thread_id.to_owned()));
        Ok(())
    }

    async fn load_thread(
        &self,
        working_dir: &std::path::Path,
        thread_id: &str,
    ) -> Result<LoadedThread> {
        self.loaded_threads
            .lock()
            .unwrap()
            .push((working_dir.to_owned(), thread_id.to_owned()));
        Ok(LoadedThread {
            messages: vec![ThreadMessage {
                id: "saved-user-1".into(),
                content: ThreadMessageContent::User {
                    text: "Saved prompt".to_owned(),
                    images: Vec::new(),
                },
            }],
            context_usage: None,
            title: None,
            active_turn: self.loaded_thread_active_turn,
        })
    }

    async fn open_session(
        &self,
        working_dir: &std::path::Path,
        thread_id: &str,
    ) -> Result<SessionHandle> {
        self.opened_sessions
            .lock()
            .unwrap()
            .push((working_dir.to_owned(), thread_id.to_owned()));
        let started_settings = Arc::clone(&self.started_settings);
        let started_permission_modes = Arc::clone(&self.started_permission_modes);
        let started_threads = Arc::clone(&self.started_threads);
        let started_prompts = Arc::clone(&self.started_prompts);
        let started_working_dirs = Arc::clone(&self.started_working_dirs);
        let session_forks = Arc::clone(&self.session_forks);
        let closed_sessions = Arc::clone(&self.closed_sessions);
        let working_dir = working_dir.to_owned();
        let thread_id = thread_id.to_owned();
        let (event_tx, events) = mpsc::channel(16);
        *self.session_event_tx.lock().unwrap() = Some(event_tx.clone());
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _keep_events_open = event_tx;
            loop {
                tokio::select! {
                    _ = task_shutdown.cancelled() => break,
                    command = cmd_rx.recv() => match command {
                        Some(SessionCommand::Prompt { input, ack }) => {
                            started_settings.lock().unwrap().push(input.model_settings);
                            started_permission_modes
                                .lock()
                                .unwrap()
                                .push(input.permission_mode);
                            started_threads.lock().unwrap().push(thread_id.clone());
                            started_prompts.lock().unwrap().push(input.prompt);
                            started_working_dirs.lock().unwrap().push(working_dir.clone());
                            let _ = ack.send(Ok(()));
                        }
                        Some(SessionCommand::Fork { ack }) => {
                            session_forks.lock().unwrap().push(thread_id.clone());
                            let _ = ack.send(Ok(format!("{thread_id}-fork")));
                        }
                        Some(SessionCommand::Close { done }) => {
                            closed_sessions.lock().unwrap().push(thread_id.clone());
                            let _ = done.send(());
                            break;
                        }
                        Some(_) => {}
                        None => break,
                    },
                }
            }
        });
        let capabilities = self.session_capabilities.unwrap_or(Capabilities {
            steering: false,
            forking: true,
        });
        Ok(SessionHandle::new(events, cmd_tx, shutdown).with_capabilities(capabilities))
    }

    fn subscribe(&self) -> Option<mpsc::Receiver<HarnessEvent>> {
        self.event_rx.lock().unwrap().take()
    }

    async fn shutdown(&self) {
        self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
    }
}
