use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Agent, Client,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema::*},
};
use t2code_harness::{
    ActivityStatus, AgentActivityKind, ApprovalDecision, Harness, HarnessError, RunEvent,
    RunHandle, RunOutcome, RunRequest, ThreadMessageContent,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{AcpHarness, connection::Connection};

#[derive(Default)]
struct AgentState {
    calls: Mutex<Vec<String>>,
    next_session: AtomicUsize,
    release: Notify,
    cancelled: CancellationToken,
    steering_outcome: Mutex<String>,
    steered: Notify,
}

impl AgentState {
    fn record(&self, value: impl Into<String>) {
        self.calls.lock().unwrap().push(value.into());
    }
}

async fn harness_with_capabilities(
    capabilities: AgentCapabilities,
) -> (AcpHarness, Arc<AgentState>) {
    let state = Arc::new(AgentState::default());
    let create_state = state.clone();
    let load_state = state.clone();
    let list_state = state.clone();
    let close_state = state.clone();
    let delete_state = state.clone();
    let prompt_state = state.clone();
    let cancel_state = state.clone();
    let steering_state = state.clone();
    let agent = Agent
        .v1()
        .on_receive_request(
            async move |request: InitializeRequest, responder, _cx| {
                assert_eq!(request.protocol_version, ProtocolVersion::V1);
                assert!(!request.client_capabilities.terminal);
                assert!(!request.client_capabilities.fs.write_text_file);
                responder.respond(
                    InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(capabilities.clone())
                        .meta(Meta::from_iter([(
                            "steering".to_owned(),
                            serde_json::json!({"supported": true}),
                        )])),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, _cx| {
                assert!(request.cwd.is_absolute());
                let id = format!(
                    "created-{}",
                    create_state.next_session.fetch_add(1, Ordering::Relaxed)
                );
                create_state.record(format!("new:{id}"));
                responder.respond(NewSessionResponse::new(id).config_options(vec![
                    SessionConfigOption::select(
                        "model",
                        "Model",
                        "test-model",
                        vec![SessionConfigSelectOption::new("test-model", "Test model")],
                    ),
                    SessionConfigOption::select(
                        "reasoning_effort",
                        "Reasoning",
                        "high",
                        vec![SessionConfigSelectOption::new("high", "High")],
                    ),
                ]))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                load_state.record(format!("load:{}", request.session_id));
                cx.send_notification(SessionNotification::new(
                    request.session_id.clone(),
                    SessionUpdate::UserMessageChunk(ContentChunk::new("original".into())),
                ))?;
                cx.send_notification(SessionNotification::new(
                    request.session_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new("history".into())),
                ))?;
                responder.respond(LoadSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ListSessionsRequest, responder, _cx| {
                list_state.record(format!("list:{:?}", request.cursor));
                let cwd = std::env::current_dir().unwrap();
                if request.cursor.is_none() {
                    responder.respond(
                        ListSessionsResponse::new(vec![
                            SessionInfo::new("existing", cwd).title("Saved thread"),
                        ])
                        .next_cursor("next".to_owned()),
                    )
                } else {
                    responder.respond(ListSessionsResponse::new(vec![SessionInfo::new(
                        "other", cwd,
                    )]))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CloseSessionRequest, responder, _cx| {
                close_state.record(format!("close:{}", request.session_id));
                responder.respond(CloseSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: DeleteSessionRequest, responder, _cx| {
                delete_state.record(format!("delete:{}", request.session_id));
                responder.respond(DeleteSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |request: CancelNotification, _cx| {
                cancel_state.record(format!("cancel:{}", request.session_id));
                cancel_state.cancelled.cancel();
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                let state = prompt_state.clone();
                let prompt_cx = cx.clone();
                cx.spawn(async move {
                    let ContentBlock::Text(text) = &request.prompt[0] else {
                        panic!("expected text")
                    };
                    let text = text.text.clone();
                    state.record(format!("prompt:{}:{text}", request.session_id));
                    if text == "reject" {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data("rejected follow-up"),
                        );
                    }
                    let mut stop = StopReason::EndTurn;
                    if text == "permission" {
                        let call = ToolCall::new("tool-1", "Run pwd")
                            .kind(ToolKind::Execute)
                            .status(ToolCallStatus::InProgress)
                            .raw_input(serde_json::json!({"command": "pwd"}));
                        prompt_cx.send_notification(SessionNotification::new(
                            request.session_id.clone(),
                            SessionUpdate::ToolCall(call.clone()),
                        ))?;
                        let response = prompt_cx
                            .send_request(RequestPermissionRequest::new(
                                request.session_id.clone(),
                                call.into(),
                                vec![
                                    PermissionOption::new(
                                        "always",
                                        "Always allow",
                                        PermissionOptionKind::AllowAlways,
                                    ),
                                    PermissionOption::new(
                                        "deny",
                                        "Deny",
                                        PermissionOptionKind::RejectOnce,
                                    ),
                                    PermissionOption::new(
                                        "once",
                                        "Allow once",
                                        PermissionOptionKind::AllowOnce,
                                    ),
                                ],
                            ))
                            .block_task()
                            .await?;
                        let decision = match response.outcome {
                            RequestPermissionOutcome::Selected(selected) => {
                                selected.option_id.to_string()
                            }
                            _ => {
                                stop = StopReason::Cancelled;
                                "cancelled".to_owned()
                            }
                        };
                        state.record(format!("permission:{decision}"));
                        prompt_cx.send_notification(SessionNotification::new(
                            request.session_id.clone(),
                            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                "tool-1",
                                ToolCallUpdateFields::new()
                                    .status(ToolCallStatus::Completed)
                                    .content(vec![ToolCallContent::from("/project")]),
                            )),
                        ))?;
                    }
                    prompt_cx.send_notification(SessionNotification::new(
                        request.session_id.clone(),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            format!("answer {text}").into(),
                        )),
                    ))?;
                    if text == "queue" {
                        state.release.notified().await;
                    }
                    if text == "hold" {
                        state.cancelled.cancelled().await;
                        stop = StopReason::Cancelled;
                    }
                    responder.respond(PromptResponse::new(stop))
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        );
    let agent = agent.on_receive_request(
        async move |request: agent_client_protocol::UntypedMessage, responder, _cx| {
            if request.method() != "_session/steering" {
                return Ok(agent_client_protocol::Handled::No {
                    message: (request, responder),
                    retry: false,
                });
            }
            assert_eq!(
                request.params()["_meta"]["steering"]["idleBehavior"],
                "promptRequired"
            );
            let outcome = steering_state.steering_outcome.lock().unwrap().clone();
            let outcome = if outcome.is_empty() {
                "injected"
            } else {
                &outcome
            };
            steering_state.record(format!("steer:{outcome}"));
            responder.respond(serde_json::json!({"outcome": outcome}))?;
            steering_state.steered.notify_one();
            Ok(agent_client_protocol::Handled::Yes)
        },
        agent_client_protocol::on_receive_request!(),
    );
    let connection = Connection::open_transport(agent).await.unwrap();
    let harness = AcpHarness::new("test", "Test", "unused", std::iter::empty::<String>());
    *harness.connection.lock().await = Some(Arc::new(connection));
    (harness, state)
}

async fn harness() -> (AcpHarness, Arc<AgentState>) {
    harness_with_capabilities(
        AgentCapabilities::new()
            .load_session(true)
            .session_capabilities(
                SessionCapabilities::new()
                    .list(SessionListCapabilities::new())
                    .delete(SessionDeleteCapabilities::new())
                    .close(SessionCloseCapabilities::new()),
            ),
    )
    .await
}

async fn start(harness: &AcpHarness, thread_id: &str, prompt: &str) -> RunHandle {
    harness
        .start(RunRequest {
            working_dir: std::env::current_dir().unwrap(),
            thread_id: thread_id.to_owned(),
            prompt: prompt.to_owned(),
        })
        .await
        .unwrap()
}

async fn next(run: &mut RunHandle) -> RunEvent {
    tokio::time::timeout(Duration::from_secs(5), run.next_event())
        .await
        .expect("run timed out")
        .expect("run disconnected")
}

async fn finish(run: &mut RunHandle) -> Vec<RunEvent> {
    let mut events = Vec::new();
    loop {
        let event = next(run).await;
        let finished = matches!(event, RunEvent::Finished(_));
        events.push(event);
        if finished {
            return events;
        }
    }
}

#[tokio::test]
async fn paginates_sessions_and_replays_history_once() {
    let (harness, state) = harness().await;
    let cwd = std::env::current_dir().unwrap();
    let threads = harness.list_threads(&cwd).await.unwrap();
    assert_eq!(
        threads
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>(),
        vec!["existing", "other"]
    );
    let messages = harness.load_thread(&cwd, "existing").await.unwrap();
    assert_eq!(messages.len(), 2);
    assert!(
        matches!(&messages[0].content, ThreadMessageContent::User { text } if text == "original")
    );
    assert!(
        matches!(&messages[1].content, ThreadMessageContent::Assistant { text } if text == "history")
    );
    let mut run = start(&harness, "existing", "continue").await;
    let events = finish(&mut run).await;
    assert!(matches!(
        events.last(),
        Some(RunEvent::Finished(RunOutcome::Succeeded))
    ));
    assert!(!events.iter().any(
        |event| matches!(event, RunEvent::AssistantTextDelta { delta, .. } if delta == "history")
    ));
    let messages = harness.load_thread(&cwd, "existing").await.unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(
        state
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "load:existing")
            .count(),
        1
    );
}

#[tokio::test]
async fn retains_new_sessions_and_distinguishes_messages_between_prompts() {
    let (harness, state) = harness().await;
    let cwd = std::env::current_dir().unwrap();
    let thread = harness.create_thread(&cwd).await.unwrap();
    assert_eq!(thread.model, "test-model");
    assert_eq!(thread.reasoning_effort, "high");
    let mut first = start(&harness, &thread.id, "first").await;
    let first = finish(&mut first).await;
    let mut second = start(&harness, &thread.id, "second").await;
    let second = finish(&mut second).await;
    let message_id = |events: Vec<RunEvent>| {
        events
            .into_iter()
            .find_map(|event| match event {
                RunEvent::AssistantTextDelta { item_id, .. } => Some(item_id),
                _ => None,
            })
            .unwrap()
    };
    assert_ne!(message_id(first), message_id(second));
    assert!(
        !state
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("load:"))
    );
}

#[tokio::test]
async fn selects_allow_once_by_kind_and_merges_partial_tool_updates() {
    let (harness, state) = harness().await;
    let mut run = start(&harness, "existing", "permission").await;
    loop {
        if let RunEvent::ApprovalRequired(request) = next(&mut run).await {
            run.respond(request.id, ApprovalDecision::Allow)
                .await
                .unwrap();
            break;
        }
    }
    let events = finish(&mut run).await;
    assert!(
        state
            .calls
            .lock()
            .unwrap()
            .contains(&"permission:once".to_owned())
    );
    assert!(events.iter().any(|event| matches!(event,
        RunEvent::Activity { activity, .. } if activity.status == Some(ActivityStatus::Completed)
            && matches!(&activity.kind, AgentActivityKind::CommandExecution { command, output, .. }
                if command == "pwd" && output.as_deref() == Some("/project")))));
}

#[tokio::test]
async fn cancellation_answers_pending_permissions_and_keeps_the_connection_usable() {
    let (harness, state) = harness().await;
    let mut run = start(&harness, "existing", "permission").await;
    loop {
        if matches!(next(&mut run).await, RunEvent::ApprovalRequired(_)) {
            break;
        }
    }
    run.cancel();
    let events = finish(&mut run).await;
    assert!(matches!(
        events.last(),
        Some(RunEvent::Finished(RunOutcome::Cancelled))
    ));
    assert!(
        state
            .calls
            .lock()
            .unwrap()
            .contains(&"permission:cancelled".to_owned())
    );
    let mut next_run = start(&harness, "existing", "after cancel").await;
    assert!(matches!(
        finish(&mut next_run).await.last(),
        Some(RunEvent::Finished(RunOutcome::Succeeded))
    ));
}

#[tokio::test]
async fn queues_follow_ups_until_the_current_prompt_finishes() {
    let (harness, state) = harness().await;
    let mut run = start(&harness, "existing", "queue").await;
    loop {
        if matches!(next(&mut run).await, RunEvent::AssistantTextDelta { .. }) {
            break;
        }
    }
    run.queue_follow_up("follow-1".to_owned(), "second".to_owned())
        .unwrap();
    state.release.notify_one();
    let events = finish(&mut run).await;
    let accepted = events
        .iter()
        .position(
            |event| matches!(event, RunEvent::FollowUpAccepted { id, .. } if id == "follow-1"),
        )
        .unwrap();
    let answer = events.iter().position(|event| matches!(event, RunEvent::AssistantTextDelta { delta, .. } if delta == "answer second")).unwrap();
    assert!(accepted < answer);
    assert!(matches!(
        events.last(),
        Some(RunEvent::Finished(RunOutcome::Succeeded))
    ));
}

#[tokio::test]
async fn rejects_follow_ups_that_the_agent_rejects() {
    let (harness, state) = harness().await;
    let mut run = start(&harness, "existing", "queue").await;
    loop {
        if matches!(next(&mut run).await, RunEvent::AssistantTextDelta { .. }) {
            break;
        }
    }
    run.queue_follow_up("rejected".to_owned(), "reject".to_owned())
        .unwrap();
    state.release.notify_one();
    let events = finish(&mut run).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RunEvent::FollowUpAccepted { .. }))
    );
    assert!(
        events.iter().any(
            |event| matches!(event, RunEvent::FollowUpRejected { id, .. } if id == "rejected")
        )
    );
    assert!(matches!(
        events.last(),
        Some(RunEvent::Finished(RunOutcome::Failed(_)))
    ));
}

#[tokio::test]
async fn runs_independent_sessions_and_rejects_a_second_run_in_the_same_session() {
    let (harness, _state) = harness().await;
    let mut held = start(&harness, "held", "hold").await;
    loop {
        if matches!(next(&mut held).await, RunEvent::AssistantTextDelta { .. }) {
            break;
        }
    }
    let mut busy = start(&harness, "held", "second").await;
    assert!(matches!(
        finish(&mut busy).await.last(),
        Some(RunEvent::Finished(RunOutcome::Failed(
            HarnessError::ThreadBusy
        )))
    ));
    let mut other = start(&harness, "other", "parallel").await;
    assert!(matches!(
        finish(&mut other).await.last(),
        Some(RunEvent::Finished(RunOutcome::Succeeded))
    ));
    held.cancel();
    assert!(matches!(
        finish(&mut held).await.last(),
        Some(RunEvent::Finished(RunOutcome::Cancelled))
    ));
}

#[tokio::test]
async fn checks_optional_capabilities_and_deletes_without_requiring_close() {
    let (harness, state) = harness_with_capabilities(
        AgentCapabilities::new()
            .load_session(true)
            .session_capabilities(
                SessionCapabilities::new().delete(SessionDeleteCapabilities::new()),
            ),
    )
    .await;
    let cwd = std::env::current_dir().unwrap();
    assert!(
        harness
            .list_threads(&cwd)
            .await
            .unwrap_err()
            .to_string()
            .contains("session/list")
    );
    let thread = harness.create_thread(&cwd).await.unwrap();
    harness.delete_thread(&cwd, &thread.id).await.unwrap();
    assert!(
        state
            .calls
            .lock()
            .unwrap()
            .contains(&format!("delete:{}", thread.id))
    );
    assert!(
        !state
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("close:"))
    );
}

#[tokio::test]
#[ignore = "requires codex-acp on PATH or T2CODE_TEST_ACP; initializes only, without a model request"]
async fn installed_codex_adapter_negotiates_acp() {
    let program = std::env::var("T2CODE_TEST_ACP").unwrap_or_else(|_| "codex-acp".to_owned());
    let connection = Connection::open(&[program]).await.unwrap();
    assert!(connection.capabilities.load_session);
    assert!(connection.capabilities.session_capabilities.list.is_some());
    connection.disconnect();
}

#[tokio::test]
async fn steers_a_running_prompt_when_the_adapter_supports_the_extension() {
    let (harness, state) = harness().await;
    let harness = harness.with_steering(|_| true);
    let mut run = start(&harness, "existing", "queue").await;
    loop {
        if matches!(next(&mut run).await, RunEvent::AssistantTextDelta { .. }) {
            break;
        }
    }
    run.queue_follow_up("steered".to_owned(), "adjust".to_owned())
        .unwrap();
    loop {
        if let RunEvent::FollowUpAccepted { id, .. } = next(&mut run).await {
            assert_eq!(id, "steered");
            break;
        }
    }
    assert!(
        state
            .calls
            .lock()
            .unwrap()
            .contains(&"steer:injected".to_owned())
    );
    state.release.notify_one();
    assert!(matches!(
        finish(&mut run).await.last(),
        Some(RunEvent::Finished(RunOutcome::Succeeded))
    ));
    assert!(
        !state
            .calls
            .lock()
            .unwrap()
            .contains(&"prompt:existing:adjust".to_owned())
    );
}

#[tokio::test]
async fn starts_a_normal_prompt_when_steering_reports_an_idle_race() {
    let (harness, state) = harness().await;
    let harness = harness.with_steering(|_| true);
    *state.steering_outcome.lock().unwrap() = "promptRequired".to_owned();
    let mut run = start(&harness, "existing", "queue").await;
    loop {
        if matches!(next(&mut run).await, RunEvent::AssistantTextDelta { .. }) {
            break;
        }
    }
    run.queue_follow_up("queued".to_owned(), "adjust".to_owned())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.steered.notified())
        .await
        .unwrap();
    assert!(
        !state
            .calls
            .lock()
            .unwrap()
            .contains(&"prompt:existing:adjust".to_owned())
    );
    state.release.notify_one();
    let events = finish(&mut run).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RunEvent::FollowUpAccepted { id, .. } if id == "queued"))
    );
    assert!(
        state
            .calls
            .lock()
            .unwrap()
            .contains(&"prompt:existing:adjust".to_owned())
    );
    assert!(matches!(
        events.last(),
        Some(RunEvent::Finished(RunOutcome::Succeeded))
    ));
}

#[test]
fn missing_one_time_permission_options_never_grant_persistent_access() {
    let options = vec![PermissionOption::new(
        "always",
        "Always allow",
        PermissionOptionKind::AllowAlways,
    )];
    assert!(matches!(
        crate::run::permission_outcome(&options, ApprovalDecision::Allow),
        RequestPermissionOutcome::Cancelled
    ));
}

#[test]
fn edit_updates_replace_the_pending_tool_and_keep_diff_context() {
    let mut history = crate::history::History::default();
    let pending = history.apply(
        SessionUpdate::ToolCall(
            ToolCall::new("edit", "Edit file")
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::InProgress),
        ),
        true,
    );
    let completed = history.apply(
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "edit",
            ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![ToolCallContent::Diff(
                    Diff::new("/project/file", "same\nnew\nlast\n").old_text("same\nold\nlast\n"),
                )]),
        )),
        true,
    );
    let RunEvent::Activity {
        item_id: pending_id,
        ..
    } = &pending[0]
    else {
        panic!("expected activity")
    };
    let RunEvent::Activity { item_id, activity } = &completed[0] else {
        panic!("expected activity")
    };
    assert_eq!(pending_id, item_id);
    assert_eq!(history.messages().len(), 1);
    let AgentActivityKind::FileChange { change } = &activity.kind else {
        panic!("expected file change")
    };
    assert!(change.diff.contains(" same\n-old\n+new\n last\n"));
}
