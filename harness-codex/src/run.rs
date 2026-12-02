use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use codex_codes::{Notification, RequestId, ServerMessage, TurnInterruptParams, TurnStatus};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{
    error,
    events::{ApprovalKind, belongs_to_turn, normalize_approval, normalize_run_notification},
    session::{
        CodexSession, ResumeError, STARTUP_TIMEOUT, configured_thread_params as thread_params,
        configured_turn_params as turn_params, connect,
    },
};
use t2code_harness::{
    AgentStatus, ApprovalRequest, ApprovalResponse, FollowUpRequest, HarnessError, RunEvent,
    RunRequest,
};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn run(
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    approvals: mpsc::Receiver<ApprovalResponse>,
    follow_ups: mpsc::Receiver<FollowUpRequest>,
    cancel: &CancellationToken,
) -> Result<()> {
    events.send(RunEvent::Status(AgentStatus::Starting)).await?;
    let mut client = tokio::select! {
        result = connect(&request.working_dir) => Box::new(result?) as Box<dyn CodexSession>,
        _ = cancel.cancelled() => bail!("Cancelled"),
        _ = events.closed() => bail!("Run closed"),
    };
    let result = run_with_session(
        client.as_mut(),
        request,
        events,
        approvals,
        follow_ups,
        cancel,
    )
    .await;
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

async fn run_with_session<C: CodexSession + ?Sized>(
    client: &mut C,
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    approvals: mpsc::Receiver<ApprovalResponse>,
    follow_ups: mpsc::Receiver<FollowUpRequest>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut active_turn = None;
    let result = tokio::select! {
        result = drive(client, request, events, approvals, follow_ups, &mut active_turn) => result,
        _ = cancel.cancelled() => Err(anyhow!("Cancelled")),
        _ = events.closed() => Err(anyhow!("Run closed")),
    };
    if result.is_err()
        && let Some(turn) = active_turn
    {
        let _ = timeout(SHUTDOWN_TIMEOUT, client.interrupt(&turn)).await;
    }
    result
}

struct PendingApproval {
    id: RequestId,
    kind: ApprovalKind,
}

async fn drive<C: CodexSession + ?Sized>(
    client: &mut C,
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    mut approvals: mpsc::Receiver<ApprovalResponse>,
    mut follow_ups: mpsc::Receiver<FollowUpRequest>,
    active_turn: &mut Option<TurnInterruptParams>,
) -> Result<()> {
    let requested_thread_id = request.thread_id;
    let created_for_run = requested_thread_id.is_none();
    let thread_id = if let Some(requested_thread_id) = requested_thread_id.as_ref() {
        match timeout(
            STARTUP_TIMEOUT,
            client.resume_thread(requested_thread_id.clone()),
        )
        .await
        {
            Ok(Ok(())) => requested_thread_id.clone(),
            Ok(Err(ResumeError::NoSavedRollout)) => {
                let params = thread_params(&request.working_dir, &request.settings)?;
                timeout(STARTUP_TIMEOUT, client.begin_thread(params))
                    .await
                    .context("Codex thread creation timed out")??
                    .id
            }
            Ok(Err(ResumeError::Failed(error))) => {
                return Err(error).context("could not resume Codex thread");
            }
            Err(error) => return Err(error).context("Codex thread resume timed out"),
        }
    } else {
        let params = thread_params(&request.working_dir, &request.settings)?;
        let mut thread = timeout(STARTUP_TIMEOUT, client.begin_thread(params))
            .await
            .context("Codex thread creation timed out")??;
        thread.preview = request.prompt.lines().next().unwrap_or_default().to_owned();
        let id = thread.id.clone();
        events.send(RunEvent::ThreadCreated(thread)).await?;
        id
    };
    if !created_for_run && requested_thread_id.as_deref() != Some(thread_id.as_str()) {
        events
            .send(RunEvent::ThreadIdChanged(thread_id.clone()))
            .await?;
    }
    let turn_id = timeout(
        STARTUP_TIMEOUT,
        client.begin_turn(turn_params(
            thread_id.clone(),
            request.prompt,
            &request.settings,
        )),
    )
    .await
    .context("Codex did not start the run in time")??;
    let expected_turn_id = turn_id.clone();
    *active_turn = Some(TurnInterruptParams {
        thread_id: thread_id.clone(),
        turn_id,
    });
    let mut pending = HashMap::<String, PendingApproval>::new();
    let mut next_approval = 0_u64;
    let mut reconnecting = false;

    loop {
        tokio::select! {
            biased;
            Some(follow_up) = follow_ups.recv() => {
                let id = follow_up.id;
                let text = follow_up.text.clone();
                let result = client
                    .steer_turn(thread_id.clone(), expected_turn_id.clone(), text.clone())
                    .await
                    .map_err(error::normalize);
                let event = match result {
                    Ok(()) => RunEvent::FollowUpAccepted { id, text },
                    Err(error) => RunEvent::FollowUpRejected { id, error },
                };
                events.send(event).await?;
            }
            message = client.next_message() => {
                match message?.ok_or(HarnessError::Disconnected)? {
                    ServerMessage::Notification(Notification::TurnCompleted(event))
                        if event.turn.id == expected_turn_id => {
                        return match event.turn.status {
                            TurnStatus::Completed => Ok(()),
                            status => Err(anyhow!("{}", event.turn.error
                                .map(|error| error.message).unwrap_or_else(|| format!("Run {status:?}")))),
                        };
                    }
                    ServerMessage::Notification(Notification::TurnCompleted(_)) => {}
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
                    ServerMessage::Notification(notification)
                        if belongs_to_turn(&notification, &expected_turn_id) => {
                        for event in normalize_run_notification(notification, &mut reconnecting) {
                            events.send(event).await?;
                        }
                    }
                    ServerMessage::Notification(_) => {}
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
    use codex_codes::ServerRequest;
    use serde_json::json;
    use std::sync::Arc;

    use t2code_harness::{ApprovalDecision, HarnessThread, RunHandle};

    struct FakeSession {
        messages: mpsc::UnboundedReceiver<ServerMessage>,
        approval_recorded: Option<tokio::sync::oneshot::Sender<()>>,
        steer_recorded: Option<tokio::sync::oneshot::Sender<()>>,
        resume_error: Option<codex_codes::Error>,
        resume_without_rollout: bool,
        resumed_thread: Option<String>,
        started_thread: bool,
        started_turn: Option<(String, String)>,
        started_prompts: Arc<tokio::sync::Mutex<Vec<String>>>,
        begin_turn_barrier: Option<Arc<tokio::sync::Barrier>>,
        approvals: Vec<(RequestId, ApprovalKind, ApprovalDecision)>,
        steers: Vec<(String, String, String)>,
    }

    #[async_trait]
    impl CodexSession for FakeSession {
        async fn begin_thread(
            &mut self,
            params: codex_codes::ThreadStartParams,
        ) -> Result<HarnessThread> {
            assert_eq!(params.ephemeral, Some(false));
            self.started_thread = true;
            Ok(HarnessThread {
                id: "thread-created".to_owned(),
                name: None,
                preview: String::new(),
                working_dir: params.cwd.map(std::path::PathBuf::from),
                model: "test-model".to_owned(),
                reasoning_effort: "high".to_owned(),
            })
        }

        async fn resume_thread(
            &mut self,
            thread_id: String,
        ) -> std::result::Result<(), ResumeError> {
            if let Some(error) = self.resume_error.take() {
                return Err(ResumeError::Failed(error.into()));
            }
            if self.resume_without_rollout {
                return Err(ResumeError::NoSavedRollout);
            }
            self.resumed_thread = Some(thread_id);
            Ok(())
        }

        async fn begin_turn(&mut self, params: codex_codes::TurnStartParams) -> Result<String> {
            let thread_id = params.thread_id;
            let prompt = match params.input.into_iter().next().unwrap() {
                codex_codes::UserInput::Text { text, .. } => text,
                _ => panic!("expected text input"),
            };
            self.started_prompts.lock().await.push(prompt.clone());
            self.started_turn = Some((thread_id, prompt));
            if let Some(barrier) = &self.begin_turn_barrier {
                barrier.wait().await;
            }
            Ok("turn-1".to_owned())
        }

        async fn steer_turn(
            &mut self,
            thread_id: String,
            turn_id: String,
            prompt: String,
        ) -> Result<()> {
            self.steers.push((thread_id, turn_id, prompt));
            if let Some(signal) = self.steer_recorded.take() {
                let _ = signal.send(());
            }
            Ok(())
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

        async fn shutdown(self: Box<Self>) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn harness_reports_thread_conflicts_as_typed_failures() {
        let directory = tempfile::tempdir().unwrap();
        for (conflict, expected) in [
            ("turn", HarnessError::ThreadBusy),
            ("writer", HarnessError::ThreadInUse),
        ] {
            let (_wire_tx, wire_rx) = mpsc::unbounded_channel();
            let mut client = FakeSession {
                messages: wire_rx,
                approval_recorded: None,
                steer_recorded: None,
                resume_error: Some(codex_codes::Error::JsonRpc {
                    code: -32600,
                    message: format!("thread thread-1 already has an active {conflict}"),
                    data: None,
                }),
                resume_without_rollout: false,
                resumed_thread: None,
                started_thread: false,
                started_turn: None,
                started_prompts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                begin_turn_barrier: None,
                approvals: Vec::new(),
                steers: Vec::new(),
            };
            let (events, _event_rx) = mpsc::channel(8);
            let (_approval_tx, approvals) = mpsc::channel(1);
            let (_follow_up_tx, follow_ups) = mpsc::channel(1);
            let error = run_with_session(
                &mut client,
                RunRequest {
                    settings: Default::default(),
                    working_dir: directory.path().to_owned(),
                    thread_id: Some("thread-1".to_owned()),
                    prompt: "hello".to_owned(),
                },
                &events,
                approvals,
                follow_ups,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert_eq!(error::normalize(error), expected);
        }
    }

    #[tokio::test]
    async fn drives_a_run_through_streaming_approval_and_completion() {
        let directory = tempfile::tempdir().unwrap();
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();
        wire_tx
            .send(ServerMessage::Notification(
                Notification::from_envelope(
                    "turn/completed",
                    Some(json!({
                        "threadId": "thread-1",
                        "turn": {"id": "old-turn", "status": "completed", "items": []}
                    })),
                )
                .unwrap(),
            ))
            .unwrap();
        wire_tx
            .send(ServerMessage::Notification(
                Notification::from_envelope(
                    "item/agentMessage/delta",
                    Some(json!({
                        "itemId": "item-1",
                        "turnId": "turn-1",
                        "delta": "Applying change."
                    })),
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

        let mut changes = vec![
            json!({"path": "src/main.rs", "kind": {"type": "update"}, "diff": "+main"}),
            json!({"path": "src/lib.rs", "kind": {"type": "add"}, "diff": "+library"}),
        ];
        for (method, status) in [
            ("item/started", "inProgress"),
            ("item/completed", "completed"),
        ] {
            wire_tx
                .send(ServerMessage::Notification(
                    Notification::from_envelope(
                        method,
                        Some(json!({
                            "turnId": "turn-1",
                            "item": {"id": "patch-1", "type": "fileChange",
                                     "status": status, "changes": changes}
                        })),
                    )
                    .unwrap(),
                ))
                .unwrap();
            changes.reverse();
        }

        let (approval_recorded, approval_was_recorded) = tokio::sync::oneshot::channel();
        let mut client = FakeSession {
            messages: wire_rx,
            approval_recorded: Some(approval_recorded),
            steer_recorded: None,
            resume_error: None,
            resume_without_rollout: false,
            resumed_thread: None,
            started_thread: false,
            started_turn: None,
            started_prompts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            begin_turn_barrier: None,
            approvals: Vec::new(),
            steers: Vec::new(),
        };
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (approval_tx, approval_rx) = mpsc::channel(1);
        let (_follow_up_tx, follow_up_rx) = mpsc::channel(1);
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
                settings: Default::default(),
                working_dir: directory.path().to_owned(),
                thread_id: Some("thread-1".to_owned()),
                prompt: "Run the tests".to_owned(),
            },
            &event_tx,
            approval_rx,
            follow_up_rx,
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

        assert_eq!(client.resumed_thread.as_deref(), Some("thread-1"));
        assert!(!client.started_thread);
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
        let file_changes = events
            .iter()
            .filter_map(|event| match event {
                RunEvent::Activity {
                    item_id,
                    activity:
                        t2code_harness::AgentActivity {
                            status,
                            kind: t2code_harness::AgentActivityKind::FileChange { change },
                        },
                } => Some((item_id.as_str(), *status, change.path.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        use t2code_harness::ActivityStatus::{Completed, Running};
        assert_eq!(
            file_changes,
            vec![
                ("patch-1:file:src/main.rs", Some(Running), "src/main.rs"),
                ("patch-1:file:src/lib.rs", Some(Running), "src/lib.rs"),
                ("patch-1:file:src/lib.rs", Some(Completed), "src/lib.rs"),
                ("patch-1:file:src/main.rs", Some(Completed), "src/main.rs"),
            ]
        );
    }

    #[tokio::test]
    async fn starts_a_new_thread_when_a_turnless_thread_has_no_saved_rollout() {
        let directory = tempfile::tempdir().unwrap();
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();
        wire_tx
            .send(ServerMessage::Notification(
                Notification::from_envelope(
                    "turn/completed",
                    Some(json!({
                        "threadId": "thread-created",
                        "turn": {"id": "turn-1", "status": "completed", "items": []}
                    })),
                )
                .unwrap(),
            ))
            .unwrap();

        let mut client = FakeSession {
            messages: wire_rx,
            approval_recorded: None,
            steer_recorded: None,
            resume_error: None,
            resume_without_rollout: true,
            resumed_thread: None,
            started_thread: false,
            started_turn: None,
            started_prompts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            begin_turn_barrier: None,
            approvals: Vec::new(),
            steers: Vec::new(),
        };
        let (events, mut received_events) = mpsc::channel(8);
        let (_approval_tx, approval_rx) = mpsc::channel(1);
        let (_follow_up_tx, follow_up_rx) = mpsc::channel(1);
        let mut active_turn = None;

        drive(
            &mut client,
            RunRequest {
                settings: Default::default(),
                working_dir: directory.path().to_owned(),
                thread_id: Some("turnless-thread".to_owned()),
                prompt: "hello".to_owned(),
            },
            &events,
            approval_rx,
            follow_up_rx,
            &mut active_turn,
        )
        .await
        .unwrap();

        assert!(client.started_thread);
        assert_eq!(
            client.started_turn,
            Some(("thread-created".to_owned(), "hello".to_owned()))
        );
        assert!(matches!(
            received_events.try_recv(),
            Ok(RunEvent::ThreadIdChanged(id)) if id == "thread-created"
        ));
    }

    #[tokio::test]
    async fn creates_a_thread_for_a_new_run_and_reports_it_before_starting_the_turn() {
        let directory = tempfile::tempdir().unwrap();
        let turn_start_barrier = Arc::new(tokio::sync::Barrier::new(2));
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();
        wire_tx
            .send(ServerMessage::Notification(
                Notification::from_envelope(
                    "turn/completed",
                    Some(json!({
                        "threadId": "thread-created",
                        "turn": {"id": "turn-1", "status": "completed", "items": []}
                    })),
                )
                .unwrap(),
            ))
            .unwrap();

        let mut client = FakeSession {
            messages: wire_rx,
            approval_recorded: None,
            steer_recorded: None,
            resume_error: None,
            resume_without_rollout: false,
            resumed_thread: None,
            started_thread: false,
            started_turn: None,
            started_prompts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            begin_turn_barrier: Some(turn_start_barrier.clone()),
            approvals: Vec::new(),
            steers: Vec::new(),
        };
        let (events, mut received_events) = mpsc::channel(8);
        let (_approval_tx, approvals) = mpsc::channel(1);
        let (_follow_up_tx, follow_ups) = mpsc::channel(1);
        let mut active_turn = None;

        let mut run = Box::pin(drive(
            &mut client,
            RunRequest {
                settings: Default::default(),
                working_dir: directory.path().to_owned(),
                thread_id: None,
                prompt: "first prompt\nmore detail".to_owned(),
            },
            &events,
            approvals,
            follow_ups,
            &mut active_turn,
        ));
        let created = tokio::select! {
            result = &mut run => panic!("run ended before reporting the new thread: {result:?}"),
            event = received_events.recv() => event.unwrap(),
        };
        assert!(matches!(
            created,
            RunEvent::ThreadCreated(thread)
                if thread.id == "thread-created"
                    && thread.preview == "first prompt"
                    && thread.working_dir.as_deref() == Some(directory.path())
                    && thread.model == "test-model"
                    && thread.reasoning_effort == "high"
        ));
        let (result, _) = tokio::join!(run, turn_start_barrier.wait());
        result.unwrap();

        assert!(client.started_thread);
        assert!(client.resumed_thread.is_none());
        assert_eq!(
            client.started_turn,
            Some((
                "thread-created".to_owned(),
                "first prompt\nmore detail".to_owned()
            ))
        );
    }

    #[tokio::test]
    async fn runs_different_threads_with_independent_codex_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let started_prompts = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let begin_turn_barrier = Arc::new(tokio::sync::Barrier::new(2));
        let make_client = |thread_id: &str| {
            let (wire_tx, wire_rx) = mpsc::unbounded_channel();
            wire_tx
                .send(ServerMessage::Notification(
                    Notification::from_envelope(
                        "turn/completed",
                        Some(json!({
                            "threadId": thread_id,
                            "turn": {"id": "turn-1", "status": "completed", "items": []}
                        })),
                    )
                    .unwrap(),
                ))
                .unwrap();
            FakeSession {
                messages: wire_rx,
                approval_recorded: None,
                steer_recorded: None,
                resume_error: None,
                resume_without_rollout: false,
                resumed_thread: None,
                started_thread: false,
                started_turn: None,
                started_prompts: Arc::clone(&started_prompts),
                begin_turn_barrier: Some(Arc::clone(&begin_turn_barrier)),
                approvals: Vec::new(),
                steers: Vec::new(),
            }
        };
        let mut first_client = make_client("thread-1");
        let mut second_client = make_client("thread-2");
        let (first_events, _first_event_rx) = mpsc::channel(8);
        let (first_approval_tx, first_approvals) = mpsc::channel(1);
        let (first_follow_up_tx, first_follow_ups) = mpsc::channel(1);
        let (second_events, _second_event_rx) = mpsc::channel(8);
        let (second_approval_tx, second_approvals) = mpsc::channel(1);
        let (second_follow_up_tx, second_follow_ups) = mpsc::channel(1);
        let first_cancel = CancellationToken::new();
        let second_cancel = CancellationToken::new();

        let (first_result, second_result) = tokio::join!(
            run_with_session(
                &mut first_client,
                RunRequest {
                    settings: Default::default(),
                    working_dir: directory.path().to_owned(),
                    thread_id: Some("thread-1".to_owned()),
                    prompt: "first prompt".to_owned(),
                },
                &first_events,
                first_approvals,
                first_follow_ups,
                &first_cancel,
            ),
            run_with_session(
                &mut second_client,
                RunRequest {
                    settings: Default::default(),
                    working_dir: directory.path().to_owned(),
                    thread_id: Some("thread-2".to_owned()),
                    prompt: "second prompt".to_owned(),
                },
                &second_events,
                second_approvals,
                second_follow_ups,
                &second_cancel,
            )
        );
        first_result.unwrap();
        second_result.unwrap();
        drop((
            first_approval_tx,
            first_follow_up_tx,
            second_approval_tx,
            second_follow_up_tx,
        ));

        assert_eq!(
            &*started_prompts.lock().await,
            &["first prompt".to_owned(), "second prompt".to_owned()]
        );
    }

    #[tokio::test]
    async fn steers_the_active_codex_turn_with_follow_up_text() {
        let directory = tempfile::tempdir().unwrap();
        let (_wire_tx, wire_rx) = mpsc::unbounded_channel();
        let (steer_recorded, steer_was_recorded) = tokio::sync::oneshot::channel();
        let mut client = FakeSession {
            messages: wire_rx,
            approval_recorded: None,
            steer_recorded: Some(steer_recorded),
            resume_error: None,
            resume_without_rollout: false,
            resumed_thread: None,
            started_thread: false,
            started_turn: None,
            started_prompts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            begin_turn_barrier: None,
            approvals: Vec::new(),
            steers: Vec::new(),
        };
        let (events, mut received_events) = mpsc::channel(8);
        let (run_event_tx, run_event_rx) = mpsc::channel(1);
        let (approval_tx, approval_rx) = mpsc::channel(1);
        let (follow_up_tx, follow_up_rx) = mpsc::channel(1);
        let handle = RunHandle::new(
            run_event_rx,
            CancellationToken::new(),
            approval_tx,
            follow_up_tx,
        );
        handle
            .queue_follow_up(
                "follow-up-1".to_owned(),
                "Please check the tests".to_owned(),
            )
            .unwrap();
        let mut active_turn = None;
        let mut drive = Box::pin(drive(
            &mut client,
            RunRequest {
                settings: Default::default(),
                working_dir: directory.path().to_owned(),
                thread_id: Some("thread-1".to_owned()),
                prompt: "Run the tests".to_owned(),
            },
            &events,
            approval_rx,
            follow_up_rx,
            &mut active_turn,
        ));

        tokio::select! {
            result = &mut drive => panic!("run ended before steering: {result:?}"),
            result = steer_was_recorded => result.unwrap(),
        }
        assert!(matches!(
            received_events.recv().await,
            Some(RunEvent::FollowUpAccepted { id, text })
                if id == "follow-up-1" && text == "Please check the tests"
        ));
        drop(drive);
        assert_eq!(
            client.steers,
            vec![(
                "thread-1".to_owned(),
                "turn-1".to_owned(),
                "Please check the tests".to_owned(),
            )]
        );
        drop(run_event_tx);
    }
}
