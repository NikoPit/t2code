use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use codex_codes::{Notification, RequestId, ServerMessage, TurnInterruptParams, TurnStatus};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    events::{ApprovalKind, normalize_approval, normalize_notification},
    session::{CodexSession, STARTUP_TIMEOUT, connect, thread_params},
};
use crate::harness::{ApprovalDecision, ApprovalRequest, ApprovalResponse, RunEvent, RunRequest};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn run(
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    approvals: mpsc::Receiver<ApprovalResponse>,
    cancel: &CancellationToken,
) -> Result<()> {
    events
        .send(RunEvent::Status("Starting Codex".to_owned()))
        .await?;
    let mut client = tokio::select! {
        result = connect(&request.working_dir) => result?,
        _ = cancel.cancelled() => bail!("Cancelled"),
        _ = events.closed() => bail!("Run closed"),
    };
    let mut active_turn = None;
    let result = tokio::select! {
        result = drive(&mut client, request, events, approvals, &mut active_turn) => result,
        _ = cancel.cancelled() => Err(anyhow!("Cancelled")),
        _ = events.closed() => Err(anyhow!("Run closed")),
    };
    if result.is_err()
        && let Some(turn) = active_turn
    {
        let _ = timeout(SHUTDOWN_TIMEOUT, client.interrupt(&turn)).await;
    }
    // The SDK owns framing, initialization, message buffering, and process cleanup.
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

struct PendingApproval {
    id: RequestId,
    kind: ApprovalKind,
}

async fn drive<C: CodexSession>(
    client: &mut C,
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    mut approvals: mpsc::Receiver<ApprovalResponse>,
    active_turn: &mut Option<TurnInterruptParams>,
) -> Result<()> {
    let thread_id = timeout(
        STARTUP_TIMEOUT,
        client.begin_thread(thread_params(&request.working_dir)?),
    )
    .await
    .context("Codex run setup timed out")??;
    let turn_id = timeout(
        STARTUP_TIMEOUT,
        client.begin_turn(thread_id.clone(), request.prompt),
    )
    .await
    .context("Codex did not start the run in time")??;
    *active_turn = Some(TurnInterruptParams { thread_id, turn_id });
    let mut pending = HashMap::<String, PendingApproval>::new();
    let mut next_approval = 0_u64;

    loop {
        tokio::select! {
            message = client.next_message() => {
                match message?.context("Codex disconnected before the run completed")? {
                    ServerMessage::Notification(Notification::TurnCompleted(event)) => {
                        return match event.turn.status {
                            TurnStatus::Completed => Ok(()),
                            status => Err(anyhow!("{}", event.turn.error
                                .map(|error| error.message).unwrap_or_else(|| format!("Run {status:?}")))),
                        };
                    }
                    ServerMessage::Notification(Notification::ServerRequestResolved(event)) => {
                        let request_id = match event.request_id {
                            codex_codes::protocol::RequestId::Variant0(id) => RequestId::String(id),
                            codex_codes::protocol::RequestId::Variant1(id) => RequestId::Integer(id),
                        };
                        if let Some(key) = pending.iter().find(|(_, p)| p.id == request_id).map(|(key, _)| key.clone()) {
                            pending.remove(&key);
                            events.send(RunEvent::ApprovalResolved { id: key }).await?;
                        }
                    }
                    ServerMessage::Notification(notification) => {
                        if let Some(event) = normalize_notification(notification) {
                            events.send(event).await?;
                        }
                    }
                    ServerMessage::Request { id, request } => {
                        if let Some((kind, description)) = normalize_approval(&request) {
                            next_approval += 1;
                            let key = next_approval.to_string();
                            pending.insert(key.clone(), PendingApproval { id, kind });
                            events.send(RunEvent::ApprovalRequired(ApprovalRequest { id: key, description })).await?;
                        } else {
                            client.reject_request(id, -32601, "t2code does not support this request yet").await?;
                            events.send(RunEvent::Diagnostic(format!("Unsupported Codex request: {}", request.method()))).await?;
                        }
                    }
                }
            }
            Some(response) = approvals.recv() => {
                if let Some(approval) = pending.remove(&response.id) {
                    client.approve(approval.id, approval.kind, response.decision).await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use codex_codes::{ServerRequest, ThreadStartParams};
    use serde_json::json;

    struct FakeSession {
        messages: mpsc::UnboundedReceiver<ServerMessage>,
        approval_recorded: Option<tokio::sync::oneshot::Sender<()>>,
        started_thread: bool,
        started_turn: Option<(String, String)>,
        approvals: Vec<(RequestId, ApprovalKind, ApprovalDecision)>,
    }

    #[async_trait]
    impl CodexSession for FakeSession {
        async fn begin_thread(&mut self, params: ThreadStartParams) -> Result<String> {
            assert_eq!(params.ephemeral, Some(true));
            self.started_thread = true;
            Ok("thread-1".to_owned())
        }

        async fn begin_turn(&mut self, thread_id: String, prompt: String) -> Result<String> {
            self.started_turn = Some((thread_id, prompt));
            Ok("turn-1".to_owned())
        }

        async fn next_message(&mut self) -> Result<Option<ServerMessage>> {
            Ok(self.messages.recv().await)
        }

        async fn approve(
            &mut self,
            id: RequestId,
            kind: ApprovalKind,
            decision: ApprovalDecision,
        ) -> Result<()> {
            self.approvals.push((id, kind, decision));
            if let Some(signal) = self.approval_recorded.take() {
                let _ = signal.send(());
            }
            Ok(())
        }

        async fn reject_request(
            &mut self,
            _id: RequestId,
            _code: i64,
            _message: &str,
        ) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&mut self, _turn: &TurnInterruptParams) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn drives_a_run_through_streaming_approval_and_completion() {
        let directory = tempfile::tempdir().unwrap();
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();
        wire_tx
            .send(ServerMessage::Notification(
                Notification::from_envelope(
                    "item/agentMessage/delta",
                    Some(json!({"itemId": "item-1", "delta": "Applying change."})),
                )
                .unwrap(),
            ))
            .unwrap();
        wire_tx
            .send(ServerMessage::Request {
                id: RequestId::String("server-approval".to_owned()),
                request: ServerRequest::from_envelope(
                    "item/commandExecution/requestApproval",
                    Some(json!({"command": "cargo test", "reason": "Run the tests"})),
                )
                .unwrap(),
            })
            .unwrap();

        let (approval_recorded, approval_was_recorded) = tokio::sync::oneshot::channel();
        let mut client = FakeSession {
            messages: wire_rx,
            approval_recorded: Some(approval_recorded),
            started_thread: false,
            started_turn: None,
            approvals: Vec::new(),
        };
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (approval_tx, approval_rx) = mpsc::channel(1);
        let mut active_turn = None;
        let consumer = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(event) = event_rx.recv().await {
                if let RunEvent::ApprovalRequired(request) = &event {
                    approval_tx
                        .send(ApprovalResponse {
                            id: request.id.clone(),
                            decision: ApprovalDecision::Deny,
                        })
                        .await
                        .unwrap();
                }
                events.push(event);
            }
            events
        });
        let mut drive = Box::pin(drive(
            &mut client,
            RunRequest {
                working_dir: directory.path().to_owned(),
                prompt: "Run the tests".to_owned(),
            },
            &event_tx,
            approval_rx,
            &mut active_turn,
        ));

        tokio::select! {
            result = &mut drive => panic!("run ended before the approval response: {result:?}"),
            result = approval_was_recorded => result.unwrap(),
        }
        wire_tx
            .send(ServerMessage::Notification(
                Notification::from_envelope(
                    "turn/completed",
                    Some(json!({
                        "threadId": "thread-1",
                        "turn": {"id": "turn-1", "status": "completed", "items": []}
                    })),
                )
                .unwrap(),
            ))
            .unwrap();
        drive.await.unwrap();
        drop(event_tx);
        let events = consumer.await.unwrap();

        assert!(client.started_thread);
        assert_eq!(
            client.started_turn,
            Some(("thread-1".to_owned(), "Run the tests".to_owned()))
        );
        assert!(matches!(
            client.approvals.as_slice(),
            [(RequestId::String(id), ApprovalKind::Command, ApprovalDecision::Deny)]
                if id == "server-approval"
        ));
        assert!(events.iter().any(|event| matches!(event,
            RunEvent::AssistantTextDelta { item_id, delta }
                if item_id == "item-1" && delta == "Applying change.")));
        assert!(events.iter().any(|event| matches!(event,
            RunEvent::ApprovalRequired(request)
                if request.description.contains("cargo test"))));
    }

    #[tokio::test]
    #[ignore = "requires an installed Codex CLI; does not send a model request"]
    async fn installed_codex_accepts_an_ephemeral_run() {
        let directory = tempfile::tempdir().unwrap();
        let mut client = connect(directory.path()).await.unwrap();
        let thread = client
            .thread_start(&thread_params(directory.path()).unwrap())
            .await
            .unwrap();
        assert!(!thread.thread.id.is_empty());
        client.shutdown().await.unwrap();
    }
}
