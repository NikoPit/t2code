mod events;
mod run;
mod session;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Harness, RunEvent, RunHandle, RunOutcome, RunRequest};

#[derive(Debug, Default)]
pub struct CodexHarness;

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> &'static str {
        "codex"
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (approval_tx, approval_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        tokio::spawn(async move {
            let result = run::run(request, &event_tx, approval_rx, &run_cancel).await;
            let outcome = match result {
                Ok(()) => RunOutcome::Succeeded,
                Err(_) if run_cancel.is_cancelled() => RunOutcome::Cancelled,
                Err(error) => RunOutcome::Failed(format!("{error:#}")),
            };
            let _ = event_tx.send(RunEvent::Finished(outcome)).await;
        });
        Ok(RunHandle::new(event_rx, cancel, approval_tx))
    }
}
