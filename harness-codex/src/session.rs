//! One long-lived app-server child per open session.
//!
//! The session owns the connection: it starts a thread (or resumes one), runs prompt turns, and
//! keeps answering the server's approval and elicitation requests until the handle is dropped.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::PathBuf,
    pin::Pin,
};

use anyhow::{Result, anyhow};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use t2code_harness::{
    AgentStatus, ApprovalResponse, ContextUsage, ElicitationAction, ElicitationResponse,
    FollowUpDelivery, FollowUpRequest, HarnessError, PromptImage, PromptInput, RunEvent,
    RunOutcome, SessionCommand, SessionHandle,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    approval::{self, PendingApproval},
    connection::{Connection, IncomingMessage, SHUTDOWN_TIMEOUT, ServerHandle},
    elicitation::{self, PendingElicitation},
    error,
    schema::{
        CommandExecutionApprovalParams, FileChangeApprovalParams, ItemDeltaNotification,
        ItemNotification, McpElicitationRequestParams, PermissionsApprovalParams,
        ServerRequestResolvedNotification, ThreadItem, ThreadNameUpdatedNotification,
        ThreadTokenUsageUpdatedNotification, ToolRequestUserInputParams, Turn, TurnNotification,
        TurnStartResponse,
    },
    threads::{self, Opened},
    transcript::LiveTranscript,
};

/// Starts a session task and returns its handle.
pub(crate) fn spawn_with(server: ServerHandle, cwd: PathBuf, thread_id: String) -> SessionHandle {
    let (event_tx, event_rx) = mpsc::channel(128);
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();

    tokio::spawn(async move {
        run(server, cwd, thread_id, event_tx, command_rx, task_shutdown).await;
    });

    SessionHandle::new(event_rx, command_tx, shutdown)
}

/// Commands that arrived while the session was still opening.
#[derive(Default)]
struct Startup {
    prompts: VecDeque<PromptInput>,
    forks: VecDeque<oneshot::Sender<Result<String>>>,
    follow_ups: Vec<FollowUpRequest>,
}

impl Startup {
    fn fail(&mut self, error: &anyhow::Error) {
        let message = format!("{error:#}");
        for ack in self.forks.drain(..) {
            let _ = ack.send(Err(anyhow!("{message}")));
        }
    }
}

enum StartupAbort {
    Cancel,
    Close(Option<oneshot::Sender<()>>),
    EventsClosed,
}

/// Waits for a command that has to interrupt the startup step the session is in.
async fn wait_startup_abort(
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    startup: &mut Startup,
    shutdown: &CancellationToken,
    events: &mpsc::Sender<RunEvent>,
) -> StartupAbort {
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return StartupAbort::Close(None),
            _ = events.closed() => return StartupAbort::EventsClosed,
            command = commands.recv() => match command {
                Some(SessionCommand::CancelTurn) => return StartupAbort::Cancel,
                Some(SessionCommand::Close { done }) => return StartupAbort::Close(Some(done)),
                Some(SessionCommand::Prompt { input, ack }) => {
                    let _ = ack.send(Ok(()));
                    startup.prompts.push_back(input);
                }
                Some(SessionCommand::Fork { ack }) => startup.forks.push_back(ack),
                Some(SessionCommand::FollowUp(follow_up)) => startup.follow_ups.push(follow_up),
                Some(SessionCommand::Approval(_) | SessionCommand::Elicitation(_)) => {}
                None => return StartupAbort::Close(None),
            },
        }
    }
}

struct Session {
    connection: Connection,
    cwd: PathBuf,
    thread_id: String,
    events: mpsc::Sender<RunEvent>,
    transcript: LiveTranscript,
    /// Last reported state of each item, so approval prompts can describe what they approve.
    items: HashMap<String, ThreadItem>,
    approvals: HashMap<String, (Value, PendingApproval)>,
    elicitations: HashMap<String, (Value, PendingElicitation)>,
    turn_id: Option<String>,
}

async fn run(
    server: ServerHandle,
    cwd: PathBuf,
    requested_thread_id: String,
    events: mpsc::Sender<RunEvent>,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: CancellationToken,
) {
    let mut startup = Startup::default();

    let connection = tokio::select! {
        result = server.connect() => match result {
            Ok(connection) => connection,
            Err(error) => {
                startup.fail(&error);
                fail_queued_commands(&mut commands, &error);
                let _ = events
                    .send(RunEvent::Finished(RunOutcome::Failed(error::normalize(error))))
                    .await;
                return;
            }
        },
        abort = wait_startup_abort(&mut commands, &mut startup, &shutdown, &events) => {
            handle_startup_abort(abort, &events, &mut commands).await;
            return;
        }
    };

    let opened = tokio::select! {
        result = threads::resume_or_start(&connection, &cwd, &requested_thread_id) => result,
        abort = wait_startup_abort(&mut commands, &mut startup, &shutdown, &events) => {
            handle_startup_abort(abort, &events, &mut commands).await;
            return;
        }
    };

    let (thread_id, resumed) = match opened {
        Ok(opened) => match opened {
            Opened::Resumed(thread) => (thread.id, true),
            Opened::Started(thread) => (thread.id, false),
        },
        Err(error) => {
            startup.fail(&error);
            fail_queued_commands(&mut commands, &error);
            let _ = events
                .send(RunEvent::Finished(RunOutcome::Failed(error::normalize(
                    error,
                ))))
                .await;
            return;
        }
    };

    if (!resumed && thread_id != requested_thread_id)
        && events
            .send(RunEvent::ThreadIdChanged(thread_id.clone()))
            .await
            .is_err()
    {
        return;
    }

    let mut incoming = connection.take_incoming();
    let mut session = Session {
        connection,
        cwd,
        thread_id,
        events: events.clone(),
        transcript: LiveTranscript::default(),
        items: HashMap::new(),
        approvals: HashMap::new(),
        elicitations: HashMap::new(),
        turn_id: None,
    };

    drive(
        &mut session,
        &mut incoming,
        &mut commands,
        &shutdown,
        startup,
    )
    .await;
}

async fn drive(
    session: &mut Session,
    incoming: &mut mpsc::UnboundedReceiver<IncomingMessage>,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: &CancellationToken,
    mut startup: Startup,
) {
    let mut close_done = None;
    let mut pending_follow_ups = std::mem::take(&mut startup.follow_ups);

    loop {
        // Queued work runs before the session waits for new commands, keeping submission order.
        if let Some(ack) = startup.forks.pop_front() {
            let forked = threads::fork(&session.connection, &session.thread_id, &session.cwd).await;
            let _ = ack.send(forked);
            continue;
        }
        if let Some(input) = startup.prompts.pop_front() {
            let exit = run_turn(
                session,
                incoming,
                commands,
                shutdown,
                input,
                std::mem::take(&mut pending_follow_ups),
            )
            .await;
            if let TurnExit::Shutdown(done) = exit {
                close_done = done;
                break;
            }
            continue;
        }

        let exit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = session.events.closed() => break,
            command = commands.recv() => match command {
                Some(SessionCommand::Prompt { input, ack }) => {
                    let _ = ack.send(Ok(()));
                    run_turn(
                        session,
                        incoming,
                        commands,
                        shutdown,
                        input,
                        std::mem::take(&mut pending_follow_ups),
                    )
                    .await
                }
                Some(SessionCommand::FollowUp(follow_up)) => {
                    session
                        .emit(RunEvent::FollowUpRejected {
                            id: follow_up.id,
                            error: HarnessError::Other(
                                "no run is currently in progress".to_owned(),
                            ),
                        })
                        .await;
                    TurnExit::KeepAlive
                }
                Some(SessionCommand::CancelTurn) => TurnExit::KeepAlive,
                Some(SessionCommand::Fork { ack }) => {
                    let forked =
                        threads::fork(&session.connection, &session.thread_id, &session.cwd).await;
                    let _ = ack.send(forked);
                    TurnExit::KeepAlive
                }
                Some(SessionCommand::Approval(response)) => {
                    session.answer_approval(response).await;
                    TurnExit::KeepAlive
                }
                Some(SessionCommand::Elicitation(response)) => {
                    session.answer_elicitation(response).await;
                    TurnExit::KeepAlive
                }
                Some(SessionCommand::Close { done }) => {
                    close_done = Some(done);
                    break;
                }
                None => break,
            },
            message = incoming.recv() => {
                let Some(message) = message else { break };
                match session.handle_message(message).await {
                    MessageOutcome::Continue => TurnExit::KeepAlive,
                    MessageOutcome::Finished(outcome) => {
                        let _ = session.events.send(RunEvent::Finished(outcome)).await;
                        TurnExit::KeepAlive
                    }
                    MessageOutcome::Closed => break,
                }
            }
        };
        if let TurnExit::Shutdown(done) = exit {
            close_done = done;
            break;
        }
    }

    session.cancel_approvals().await;
    session.cancel_elicitations().await;
    session.interrupt().await;
    let _ = tokio::time::timeout(
        SHUTDOWN_TIMEOUT,
        threads::unsubscribe(&session.connection, &session.thread_id),
    )
    .await;
    session.connection.kill();
    if let Some(done) = close_done {
        let _ = done.send(());
    }
}

async fn handle_startup_abort(
    abort: StartupAbort,
    events: &mpsc::Sender<RunEvent>,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
) {
    match abort {
        StartupAbort::Cancel => {
            let _ = events.send(RunEvent::Finished(RunOutcome::Cancelled)).await;
        }
        StartupAbort::Close(done) => {
            let _ = events.send(RunEvent::Finished(RunOutcome::Cancelled)).await;
            if let Some(done) = done {
                let _ = done.send(());
            }
        }
        StartupAbort::EventsClosed => {}
    }
    let message = anyhow!("the session closed while it was opening");
    fail_queued_commands(commands, &message);
}

/// Answers the commands queued while the session was opening, so callers see why it never opened.
fn fail_queued_commands(
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    error: &anyhow::Error,
) {
    let message = format!("{error:#}");
    while let Ok(command) = commands.try_recv() {
        match command {
            SessionCommand::Prompt { ack, .. } => {
                let _ = ack.send(Err(anyhow!("{message}")));
            }
            SessionCommand::Fork { ack } => {
                let _ = ack.send(Err(anyhow!("{message}")));
            }
            _ => {}
        }
    }
}

enum TurnExit {
    KeepAlive,
    Shutdown(Option<oneshot::Sender<()>>),
}

type SteerFuture = Pin<Box<dyn Future<Output = (FollowUpRequest, Result<Value>)> + Send>>;

async fn run_turn(
    session: &mut Session,
    incoming: &mut mpsc::UnboundedReceiver<IncomingMessage>,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: &CancellationToken,
    input: PromptInput,
    pending_follow_ups: Vec<FollowUpRequest>,
) -> TurnExit {
    if !session.emit(RunEvent::Status(AgentStatus::Starting)).await {
        return TurnExit::Shutdown(None);
    }

    let mut params = json!({
        "threadId": session.thread_id,
        "input": prompt_input(&input.prompt, &input.images),
    });
    if let Some(model) = input
        .model_settings
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
    {
        params["model"] = json!(model);
    }
    if let Some(effort) = input
        .model_settings
        .reasoning_effort
        .clone()
        .filter(|effort| !effort.trim().is_empty())
    {
        params["effort"] = json!(effort);
    }

    let mut turning = session
        .connection
        .request_future_unbounded("turn/start", params);
    // `turn/steer` needs the id of the turn it steers, so follow-ups wait until the turn exists.
    let mut unstarted_follow_ups: VecDeque<FollowUpRequest> = pending_follow_ups.into();
    let mut steering: VecDeque<SteerFuture> = VecDeque::new();
    let mut started = false;
    let mut outcome = None;

    let exit = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                session.interrupt().await;
                break TurnExit::Shutdown(None);
            }
            _ = session.events.closed() => {
                session.interrupt().await;
                break TurnExit::Shutdown(None);
            }
            response = &mut turning, if !started => {
                started = true;
                match response {
                    Ok(value) => {
                        match serde_json::from_value::<TurnStartResponse>(value) {
                            Ok(response) => {
                                if let Some(turn) = response.turn {
                                    session.turn_id = Some(turn.id);
                                }
                            }
                            Err(error) => {
                                outcome = Some(RunOutcome::Failed(HarnessError::Other(
                                    format!("unreadable turn/start response: {error}"),
                                )));
                                break TurnExit::KeepAlive;
                            }
                        }
                        if !session.emit(RunEvent::Status(AgentStatus::Working)).await {
                            break TurnExit::Shutdown(None);
                        }
                        for request in unstarted_follow_ups.drain(..) {
                            steering.push_back(steer_future(session, request));
                        }
                    }
                    Err(error) => {
                        outcome = Some(RunOutcome::Failed(error::normalize(error)));
                        break TurnExit::KeepAlive;
                    }
                }
            }
            command = commands.recv() => match command {
                Some(SessionCommand::CancelTurn) => {
                    session.emit(RunEvent::Status(AgentStatus::Cancelling)).await;
                    session.interrupt().await;
                    outcome = Some(RunOutcome::Cancelled);
                    break TurnExit::KeepAlive;
                }
                Some(SessionCommand::Close { done }) => {
                    session.interrupt().await;
                    outcome = Some(RunOutcome::Cancelled);
                    break TurnExit::Shutdown(Some(done));
                }
                Some(SessionCommand::Prompt { ack, .. }) => {
                    let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                }
                Some(SessionCommand::Fork { ack }) => {
                    let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                }
                Some(SessionCommand::FollowUp(request)) => {
                    if request.delivery == FollowUpDelivery::Queue {
                        session.emit(reject_queue(&request)).await;
                    } else if started {
                        steering.push_back(steer_future(session, request));
                    } else {
                        unstarted_follow_ups.push_back(request);
                    }
                }
                Some(SessionCommand::Approval(response)) => session.answer_approval(response).await,
                Some(SessionCommand::Elicitation(response)) => {
                    session.answer_elicitation(response).await;
                }
                None => {
                    session.interrupt().await;
                    outcome = Some(RunOutcome::Cancelled);
                    break TurnExit::Shutdown(None);
                }
            },
            steered = async { steering.front_mut().expect("non-empty steering queue").await }, if !steering.is_empty() => {
                steering.pop_front();
                let (request, result) = steered;
                let event = match result {
                    Ok(_) => RunEvent::FollowUpAccepted {
                        id: request.id,
                        text: request.text,
                        delivery: FollowUpDelivery::Steer,
                    },
                    Err(error) => RunEvent::FollowUpRejected {
                        id: request.id,
                        error: error::normalize(error),
                    },
                };
                if !session.emit(event).await {
                    break TurnExit::Shutdown(None);
                }
            }
            message = incoming.recv() => {
                let Some(message) = message else {
                    outcome = Some(RunOutcome::Failed(HarnessError::Disconnected));
                    break TurnExit::KeepAlive;
                };
                match session.handle_message(message).await {
                    MessageOutcome::Continue => {}
                    MessageOutcome::Finished(finished) => {
                        outcome = Some(finished);
                        break TurnExit::KeepAlive;
                    }
                    MessageOutcome::Closed => break TurnExit::Shutdown(None),
                }
            }
        }
    };

    session.cancel_approvals().await;
    session.cancel_elicitations().await;
    session.turn_id = None;
    for event in session.transcript.finish() {
        let _ = session.events.send(event).await;
    }
    let _ = session
        .events
        .send(RunEvent::Finished(outcome.unwrap_or(RunOutcome::Cancelled)))
        .await;
    exit
}

/// Rejects a follow-up that asked to be queued: `turn/steer` only injects into the running turn.
fn reject_queue(request: &FollowUpRequest) -> RunEvent {
    RunEvent::FollowUpRejected {
        id: request.id.clone(),
        error: HarnessError::Other("Codex cannot queue follow-up messages".to_owned()),
    }
}

fn steer_future(session: &Session, request: FollowUpRequest) -> SteerFuture {
    let connection = session.connection.clone();
    let params = json!({
        "threadId": session.thread_id,
        "expectedTurnId": session.turn_id,
        "input": prompt_input(&request.text, &request.images),
    });
    Box::pin(async move {
        let result = connection.request_future("turn/steer", params).await;
        (request, result)
    })
}

fn prompt_input(text: &str, images: &[PromptImage]) -> Vec<Value> {
    let mut input = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() || images.is_empty() {
        input.push(json!({
            "type": "text",
            "text": text,
            "text_elements": [],
        }));
    }
    for image in images {
        input.push(json!({
            "type": "image",
            "url": format!(
                "data:{};base64,{}",
                image.mime_type,
                BASE64_STANDARD.encode(image.data.as_ref()),
            ),
        }));
    }
    input
}

enum MessageOutcome {
    Continue,
    Finished(RunOutcome),
    Closed,
}

impl Session {
    async fn emit(&self, event: RunEvent) -> bool {
        self.events.send(event).await.is_ok()
    }

    async fn emit_all(&self, events: Vec<RunEvent>) -> bool {
        for event in events {
            if self.events.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    async fn handle_message(&mut self, message: IncomingMessage) -> MessageOutcome {
        match message {
            IncomingMessage::Notification { method, params } => match method.as_str() {
                "turn/completed" => {
                    let Ok(notification) = serde_json::from_value::<TurnNotification>(params)
                    else {
                        return MessageOutcome::Finished(RunOutcome::Succeeded);
                    };
                    let outcome = notification
                        .turn
                        .map_or(RunOutcome::Succeeded, turn_outcome);
                    MessageOutcome::Finished(outcome)
                }
                _ => {
                    let events = self.notification_events(&method, params).await;
                    if self.emit_all(events).await {
                        MessageOutcome::Continue
                    } else {
                        MessageOutcome::Closed
                    }
                }
            },
            IncomingMessage::Request { id, method, params } => {
                if self.handle_request(id, &method, params).await {
                    MessageOutcome::Continue
                } else {
                    MessageOutcome::Closed
                }
            }
        }
    }

    async fn notification_events(&mut self, method: &str, params: Value) -> Vec<RunEvent> {
        match method {
            "turn/started" => {
                if let Ok(notification) = serde_json::from_value::<TurnNotification>(params)
                    && let Some(turn) = notification.turn
                {
                    self.turn_id = Some(turn.id);
                }
                Vec::new()
            }
            "item/started" => match self.parse_item(params) {
                Some(item) => {
                    let events = self.transcript.item_started(item.clone());
                    self.items.insert(item.id().to_owned(), item);
                    events
                }
                None => Vec::new(),
            },
            "item/completed" => match self.parse_item(params) {
                Some(item) => {
                    let events = self.transcript.item_completed(item.clone());
                    self.items.insert(item.id().to_owned(), item);
                    events
                }
                None => Vec::new(),
            },
            "item/agentMessage/delta" => match self.item_delta(params) {
                Some((item_id, delta)) => self.transcript.agent_message_delta(&item_id, &delta),
                None => Vec::new(),
            },
            "item/commandExecution/outputDelta" => match self.item_delta(params) {
                Some((item_id, delta)) => match self.items.get(&item_id).cloned() {
                    Some(item) => self.transcript.command_output_delta(&item, &delta),
                    None => Vec::new(),
                },
                None => Vec::new(),
            },
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                match self.item_delta(params) {
                    Some((item_id, delta)) => self.transcript.reasoning_delta(&item_id, &delta),
                    None => Vec::new(),
                }
            }
            "item/reasoning/summaryPartAdded" => match self.item_delta(params) {
                Some((item_id, _)) => self.transcript.reasoning_part_added(&item_id),
                None => Vec::new(),
            },
            "thread/tokenUsage/updated" => {
                match serde_json::from_value::<ThreadTokenUsageUpdatedNotification>(params) {
                    Ok(notification) => {
                        let usage = &notification.token_usage;
                        match usage.model_context_window {
                            Some(size) if size > 0 => {
                                vec![RunEvent::ContextUsageUpdate(ContextUsage {
                                    used: usage.total.total_tokens,
                                    size,
                                    // The protocol reports tokens only; no per-thread cost exists.
                                    cost: None,
                                })]
                            }
                            _ => Vec::new(),
                        }
                    }
                    Err(_) => Vec::new(),
                }
            }
            "thread/name/updated" => {
                match serde_json::from_value::<ThreadNameUpdatedNotification>(params) {
                    Ok(notification) => vec![RunEvent::ThreadTitleChanged(
                        notification
                            .thread_name
                            .map(|name| name.trim().to_owned())
                            .filter(|name| !name.is_empty()),
                    )],
                    Err(_) => Vec::new(),
                }
            }
            "serverRequest/resolved" => {
                match serde_json::from_value::<ServerRequestResolvedNotification>(params) {
                    Ok(notification) => {
                        let key = id_key(&notification.request_id);
                        if self.approvals.remove(&key).is_some() {
                            vec![RunEvent::ApprovalResolved { id: key }]
                        } else if self.elicitations.remove(&key).is_some() {
                            vec![RunEvent::ElicitationResolved { id: key }]
                        } else {
                            Vec::new()
                        }
                    }
                    Err(_) => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn parse_item(&self, params: Value) -> Option<ThreadItem> {
        let notification: ItemNotification = serde_json::from_value(params).ok()?;
        ThreadItem::parse(&notification.item)
    }

    fn item_delta(&self, params: Value) -> Option<(String, String)> {
        let notification: ItemDeltaNotification = serde_json::from_value(params).ok()?;
        Some((notification.item_id, notification.delta))
    }

    /// Registers a server request and forwards it to the app. Returns `false` when the app is gone.
    async fn handle_request(&mut self, id: Value, method: &str, params: Value) -> bool {
        let key = id_key(&id);
        match method {
            "item/commandExecution/requestApproval" => {
                let Ok(params) = serde_json::from_value::<CommandExecutionApprovalParams>(params)
                else {
                    self.connection.respond_error(
                        &id,
                        -32602,
                        "unreadable command approval request",
                    );
                    return true;
                };
                let description = approval::command_description(&params);
                self.register_approval(key, id, PendingApproval::Command, description)
                    .await
            }
            "item/fileChange/requestApproval" => {
                let Ok(params) = serde_json::from_value::<FileChangeApprovalParams>(params) else {
                    self.connection.respond_error(
                        &id,
                        -32602,
                        "unreadable file change approval request",
                    );
                    return true;
                };
                let description =
                    approval::file_change_description(&params, self.items.get(&params.item_id));
                self.register_approval(key, id, PendingApproval::FileChange, description)
                    .await
            }
            "item/permissions/requestApproval" => {
                let Ok(params) = serde_json::from_value::<PermissionsApprovalParams>(params) else {
                    self.connection.respond_error(
                        &id,
                        -32602,
                        "unreadable permissions approval request",
                    );
                    return true;
                };
                let description = approval::permissions_description(&params);
                let kind = PendingApproval::Permissions {
                    permissions: params.permissions,
                };
                self.register_approval(key, id, kind, description).await
            }
            "mcpServer/elicitation/request" => {
                let Ok(params) = serde_json::from_value::<McpElicitationRequestParams>(params)
                else {
                    self.connection.respond(
                        &id,
                        elicitation::reply(&PendingElicitation::Mcp, ElicitationAction::Decline),
                    );
                    return true;
                };
                match elicitation::from_mcp_request(key.clone(), &params) {
                    Some((request, kind)) => {
                        self.elicitations.insert(key, (id, kind));
                        self.emit(RunEvent::ElicitationRequired(request)).await
                    }
                    None => {
                        // Modes this harness cannot present are declined so the server moves on.
                        self.connection.respond(
                            &id,
                            elicitation::reply(
                                &PendingElicitation::Mcp,
                                ElicitationAction::Decline,
                            ),
                        );
                        true
                    }
                }
            }
            "item/tool/requestUserInput" => {
                let Ok(params) = serde_json::from_value::<ToolRequestUserInputParams>(params)
                else {
                    self.connection.respond(
                        &id,
                        elicitation::reply(
                            &PendingElicitation::UserInput {
                                question_ids: Vec::new(),
                            },
                            ElicitationAction::Decline,
                        ),
                    );
                    return true;
                };
                match elicitation::from_user_input(key.clone(), &params) {
                    Some((request, kind)) => {
                        self.elicitations.insert(key, (id, kind));
                        self.emit(RunEvent::ElicitationRequired(request)).await
                    }
                    None => {
                        self.connection.respond(
                            &id,
                            elicitation::reply(
                                &PendingElicitation::UserInput {
                                    question_ids: Vec::new(),
                                },
                                ElicitationAction::Decline,
                            ),
                        );
                        true
                    }
                }
            }
            _ => {
                self.connection.respond_error(
                    &id,
                    -32601,
                    &format!("t2code does not handle `{method}`"),
                );
                true
            }
        }
    }

    async fn register_approval(
        &mut self,
        key: String,
        id: Value,
        kind: PendingApproval,
        description: String,
    ) -> bool {
        self.approvals.insert(key.clone(), (id, kind));
        self.emit(RunEvent::ApprovalRequired(
            t2code_harness::ApprovalRequest {
                id: key,
                description,
            },
        ))
        .await
    }

    async fn answer_approval(&mut self, response: ApprovalResponse) {
        if let Some((id, kind)) = self.approvals.remove(&response.id) {
            self.connection
                .respond(&id, approval::reply(&kind, response.decision));
            self.emit(RunEvent::ApprovalResolved { id: response.id })
                .await;
        }
    }

    async fn answer_elicitation(&mut self, response: ElicitationResponse) {
        if let Some((id, kind)) = self.elicitations.remove(&response.id) {
            self.connection
                .respond(&id, elicitation::reply(&kind, response.action));
            self.emit(RunEvent::ElicitationResolved { id: response.id })
                .await;
        }
    }

    async fn cancel_approvals(&mut self) {
        let pending = std::mem::take(&mut self.approvals);
        for (key, (id, kind)) in pending {
            self.connection.respond(
                &id,
                approval::reply(&kind, t2code_harness::ApprovalDecision::Deny),
            );
            let _ = self
                .events
                .send(RunEvent::ApprovalResolved { id: key })
                .await;
        }
    }

    async fn cancel_elicitations(&mut self) {
        let pending = std::mem::take(&mut self.elicitations);
        for (key, (id, kind)) in pending {
            self.connection
                .respond(&id, elicitation::reply(&kind, ElicitationAction::Cancel));
            let _ = self
                .events
                .send(RunEvent::ElicitationResolved { id: key })
                .await;
        }
    }

    /// Asks the server to stop the running turn, if any.
    ///
    /// Interruption is best effort: a turn that already finished has nothing to interrupt, and the
    /// turn's own completion notification still decides the outcome.
    async fn interrupt(&mut self) {
        let Some(turn_id) = self.turn_id.clone() else {
            return;
        };
        let request = self.connection.request_future(
            "turn/interrupt",
            json!({ "threadId": self.thread_id, "turnId": turn_id }),
        );
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, request).await;
    }
}

fn turn_outcome(turn: Turn) -> RunOutcome {
    match turn.status.as_str() {
        "completed" => RunOutcome::Succeeded,
        "interrupted" => RunOutcome::Cancelled,
        "failed" => RunOutcome::Failed(HarnessError::Other(
            turn.error
                .map(|error| error.message)
                .map(|message| message.trim().to_owned())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| "the turn failed".to_owned()),
        )),
        _ => RunOutcome::Succeeded,
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
