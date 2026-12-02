use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use agent_client_protocol::v1::schema::*;
use anyhow::{Result, bail};
use t2code_harness::{
    AgentStatus, ApprovalDecision, ApprovalRequest, ApprovalResponse, FollowUpRequest,
    HarnessError, RunEvent, RunOutcome, RunRequest,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    AcpHarness,
    connection::{Connection, Inbound, Permission, Session, request as acp_request},
};

const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

type SteeringFuture = Pin<Box<dyn Future<Output = (FollowUpRequest, Result<bool>)> + Send>>;

/// Detaches the live receiver on every return path, including failed requests.
struct LiveSession(Arc<Session>);

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.0.receiver.lock().unwrap().take();
    }
}

pub(super) async fn run(
    harness: &AcpHarness,
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    mut approvals: mpsc::Receiver<ApprovalResponse>,
    mut follow_ups: mpsc::Receiver<FollowUpRequest>,
    cancel: &CancellationToken,
) -> Result<RunOutcome> {
    events.send(RunEvent::Status(AgentStatus::Starting)).await?;
    let (connection, session, _guard) = tokio::select! {
        result = async {
            let connection = harness.connect().await?;
            let session = connection.session(&request.thread_id);
            let guard = Session::lock(&session)?;
            connection.load_session(&session, &request.working_dir, &request.thread_id).await?;
            Ok::<_, anyhow::Error>((connection, session, guard))
        } => result?,
        _ = cancel.cancelled() => return Ok(RunOutcome::Cancelled),
        _ = events.closed() => return Ok(RunOutcome::Cancelled),
    };
    let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel();
    *session.receiver.lock().unwrap() = Some(inbound_tx);
    let _live = LiveSession(session.clone());
    session
        .history
        .lock()
        .unwrap()
        .begin_prompt(request.prompt.clone());
    events.send(RunEvent::Status(AgentStatus::Working)).await?;
    let session_id = SessionId::new(request.thread_id);
    let mut prompt = Box::pin(
        connection
            .client
            .send_request(PromptRequest::new(
                session_id.clone(),
                vec![ContentBlock::from(request.prompt)],
            ))
            .block_task(),
    );
    let mut permissions = HashMap::<String, Permission>::new();
    let mut queued = VecDeque::<FollowUpRequest>::new();
    let mut next_permission = 0_u64;
    let mut active_follow_up = None;
    let supports_steering = harness
        .steering
        .is_some_and(|supported| supported(&connection.initialized))
        && connection
            .initialized
            .meta
            .as_ref()
            .and_then(|meta| meta.get("steering"))
            .and_then(|value| value.get("supported"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    let mut steering: Option<SteeringFuture> = None;
    let mut defer_steering = false;
    let mut prompt_done = false;

    let result = async {
        loop {
            if steering.is_none() {
                if prompt_done {
                    while let Ok(follow_up) = follow_ups.try_recv() {
                        queued.push_back(follow_up);
                    }
                    let Some(follow_up) = queued.pop_front() else {
                        return Ok(RunOutcome::Succeeded);
                    };
                    session.history.lock().unwrap().begin_prompt(follow_up.text.clone());
                    prompt = Box::pin(connection.client.send_request(PromptRequest::new(
                        session_id.clone(), vec![ContentBlock::from(follow_up.text.clone())],
                    )).block_task());
                    active_follow_up = Some(follow_up);
                    prompt_done = false;
                    defer_steering = false;
                } else if supports_steering && !defer_steering
                    && let Some(follow_up) = queued.pop_front()
                {
                    let connection = connection.clone();
                    let session_id = session_id.clone();
                    steering = Some(Box::pin(async move {
                        let result = steer(&connection, session_id, &follow_up.text).await;
                        (follow_up, result)
                    }));
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancel_prompt(&connection, &session_id, &mut permissions, &mut inbound_rx, &mut prompt, prompt_done).await;
                    return Ok(RunOutcome::Cancelled);
                }
                _ = events.closed() => {
                    cancel_prompt(&connection, &session_id, &mut permissions, &mut inbound_rx, &mut prompt, prompt_done).await;
                    return Ok(RunOutcome::Cancelled);
                }
                _ = connection.client.incoming_closed() => return Err(HarnessError::Disconnected.into()),
                Some(inbound) = inbound_rx.recv() => {
                    accept_follow_up(&mut active_follow_up, events).await?;
                    match inbound {
                        Inbound::Event(event) => events.send(event).await?,
                        Inbound::Permission(permission) => {
                            next_permission += 1;
                            let id = next_permission.to_string();
                            let description = permission_description(&permission.request.tool_call);
                            permissions.insert(id.clone(), *permission);
                            events.send(RunEvent::ApprovalRequired(ApprovalRequest { id, description })).await?;
                        }
                    }
                }
                Some(response) = approvals.recv() => {
                    if let Some(permission) = permissions.remove(&response.id) {
                        let outcome = permission_outcome(&permission.request.options, response.decision);
                        permission.respond(outcome)?;
                        events.send(RunEvent::ApprovalResolved { id: response.id }).await?;
                    }
                }
                Some(follow_up) = follow_ups.recv(), if queued.len() < 8 => {
                    queued.push_back(follow_up);
                }
                (follow_up, result) = async { steering.as_mut().unwrap().await }, if steering.is_some() => {
                    steering = None;
                    match result {
                        Ok(true) => {
                            session.history.lock().unwrap().begin_prompt(follow_up.text.clone());
                            events.send(RunEvent::FollowUpAccepted { id: follow_up.id, text: follow_up.text }).await?;
                        }
                        Ok(false) => {
                            queued.push_front(follow_up);
                            defer_steering = true;
                        }
                        Err(error) => {
                            events.send(RunEvent::FollowUpRejected { id: follow_up.id, error: crate::error::normalize(error) }).await?;
                        }
                    }
                }
                response = &mut prompt, if !prompt_done => {
                    let response = response?;
                    accept_follow_up(&mut active_follow_up, events).await?;
                    match response.stop_reason {
                        StopReason::EndTurn => {},
                        StopReason::Cancelled => return Ok(RunOutcome::Cancelled),
                        reason => bail!("ACP agent stopped: {reason:?}"),
                    }
                    // Preceding notifications have been dispatched by the SDK. Drain
                    // them before deciding the run is finished.
                    while let Ok(inbound) = inbound_rx.try_recv() {
                        match inbound {
                            Inbound::Event(event) => events.send(event).await?,
                            Inbound::Permission(permission) => {
                                permission.respond(RequestPermissionOutcome::Cancelled)?;
                            }
                        }
                    }
                    prompt_done = true;
                }
            }
        }
    }.await;
    if let Some(follow_up) = active_follow_up {
        queued.push_front(follow_up);
    }
    reject_follow_ups(&mut queued, &mut follow_ups, events).await;
    result
}

async fn cancel_prompt(
    connection: &Connection,
    session_id: &SessionId,
    permissions: &mut HashMap<String, Permission>,
    inbound: &mut mpsc::UnboundedReceiver<Inbound>,
    prompt: &mut (impl Future<Output = agent_client_protocol::Result<PromptResponse>> + Unpin),
    prompt_done: bool,
) {
    let _ = connection
        .client
        .send_notification(CancelNotification::new(session_id.clone()));
    for (_, permission) in permissions.drain() {
        let _ = permission.respond(RequestPermissionOutcome::Cancelled);
    }
    if prompt_done {
        return;
    }
    let drain = async {
        loop {
            tokio::select! {
                biased;
                Some(message) = inbound.recv() => {
                    if let Inbound::Permission(permission) = message {
                        let _ = permission.respond(RequestPermissionOutcome::Cancelled);
                    }
                }
                _ = &mut *prompt => break,
            }
        }
    };
    if tokio::time::timeout(CANCEL_TIMEOUT, drain).await.is_err() {
        connection.disconnect();
    }
}

/// Returns true for an injected message and false when the host must start a prompt.
async fn steer(connection: &Connection, session_id: SessionId, text: &str) -> Result<bool> {
    let params = serde_json::json!({
        "sessionId": session_id,
        "prompt": [ContentBlock::from(text.to_owned())],
        "_meta": { "steering": { "idleBehavior": "promptRequired" } },
    });
    let response = acp_request(
        &connection.client,
        agent_client_protocol::UntypedMessage::new("_session/steering", params)?,
    )
    .await?;
    let value = response;
    match value.get("outcome").and_then(serde_json::Value::as_str) {
        Some("injected") => Ok(true),
        Some("promptRequired") => Ok(false),
        _ => bail!("ACP steering failed: {value}"),
    }
}

async fn accept_follow_up(
    active: &mut Option<FollowUpRequest>,
    events: &mpsc::Sender<RunEvent>,
) -> Result<()> {
    if let Some(request) = active.take() {
        events
            .send(RunEvent::FollowUpAccepted {
                id: request.id,
                text: request.text,
            })
            .await?;
    }
    Ok(())
}

async fn reject_follow_ups(
    queued: &mut VecDeque<FollowUpRequest>,
    receiver: &mut mpsc::Receiver<FollowUpRequest>,
    events: &mpsc::Sender<RunEvent>,
) {
    while let Ok(request) = receiver.try_recv() {
        queued.push_back(request);
    }
    while let Some(request) = queued.pop_front() {
        let _ = events
            .send(RunEvent::FollowUpRejected {
                id: request.id,
                error: HarnessError::Other("Run ended before the follow-up was sent".to_owned()),
            })
            .await;
    }
}

fn permission_description(call: &ToolCallUpdate) -> String {
    let title = call
        .fields
        .title
        .as_deref()
        .or(call.fields.name.as_deref())
        .unwrap_or("The agent wants to run a tool");
    match &call.fields.raw_input {
        Some(input) if !input.is_null() => format!("{title}\n{input}"),
        _ => title.to_owned(),
    }
}

/// The UI's Allow means this operation only. Never turn it into a remembered grant.
pub(super) fn permission_outcome(
    options: &[PermissionOption],
    decision: ApprovalDecision,
) -> RequestPermissionOutcome {
    let kind = match decision {
        ApprovalDecision::Allow => PermissionOptionKind::AllowOnce,
        ApprovalDecision::Deny => PermissionOptionKind::RejectOnce,
    };
    options
        .iter()
        .find(|option| option.kind == kind)
        .map(|option| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option.option_id.clone(),
            ))
        })
        .unwrap_or(RequestPermissionOutcome::Cancelled)
}
