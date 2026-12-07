mod activity;
mod error;
mod events;
mod items;
mod models;
mod run;
mod session;
mod threads;

use anyhow::Result;
use async_trait::async_trait;
use std::path::Path;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use t2code_harness::{
    Harness, HarnessThread, ModelCatalog, ModelSettings, RunEvent, RunHandle, RunOutcome,
    RunRequest, ThreadMessage,
};

#[derive(Default)]
pub struct CodexHarness {
    pub auto_approve_requests: bool,
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
        threads::list(working_dir)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        models::list(working_dir)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread> {
        threads::create(working_dir, settings)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn delete_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()> {
        threads::delete(working_dir, thread_id)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
        threads::load(working_dir, thread_id)
            .await
            .map_err(|error| error::normalize(error).into())
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (approval_tx, approval_rx) = mpsc::channel(8);
        let (follow_up_tx, follow_up_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let auto_approve_requests = self.auto_approve_requests;
        tokio::spawn(async move {
            let result = run::run(
                request,
                &event_tx,
                approval_rx,
                follow_up_rx,
                &run_cancel,
                auto_approve_requests,
            )
            .await;
            let outcome = match result {
                Ok(()) => RunOutcome::Succeeded,
                Err(_) if run_cancel.is_cancelled() => RunOutcome::Cancelled,
                Err(error) => RunOutcome::Failed(error::normalize(error)),
            };
            let _ = event_tx.send(RunEvent::Finished(outcome)).await;
        });
        Ok(RunHandle::new(event_rx, cancel, approval_tx, follow_up_tx))
    }
}
