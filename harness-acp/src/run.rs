use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use agent_client_protocol::{
    Agent, Client, DynConnectTo, UntypedMessage,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, CompleteElicitationNotification, ContentBlock,
            CreateElicitationRequest, CreateElicitationResponse,
            ElicitationAction as AcpElicitationAction, ElicitationMode as AcpElicitationMode,
            ElicitationScope, ImageContent, InitializeResponse, LoadSessionRequest,
            NewSessionRequest, PermissionOption, PromptRequest, QuotaStatusUpdateNotification,
            RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
            ResumeSessionRequest, SessionConfigOption, SessionId, SessionNotification,
            SessionUpdate, StopReason, TextContent,
        },
    },
};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use t2code_harness::{
    AgentStatus, ApprovalRequest, ElicitationAction, ElicitationResponse, FollowUpRequest,
    HarnessError, PromptImage, PromptInput, QuotaSnapshot, RunEvent, RunOutcome, SessionCommand,
    SessionHandle,
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelMetadataCache,
    activity::{approval_description, permission_response},
    connection::{
        REQUEST_TIMEOUT, SHUTDOWN_TIMEOUT, close_session_if_supported, initialize_connection,
        send_request, send_request_raw,
    },
    elicitation::{from_acp_request, to_acp_response},
    error::{self, is_fatal_session_error, is_not_found},
    models::{apply_model_settings, apply_session_config_overrides},
    quota::{fetch_quota_if_supported, snapshot_from_notification},
    transcript::UpdateReducer,
};

pub(crate) struct SessionContext {
    pub(crate) display_name: &'static str,
    pub(crate) session_configs: Vec<(String, String)>,
    pub(crate) pending_first_turn: Arc<Mutex<HashSet<String>>>,
    pub(crate) model_cache: Arc<Mutex<ModelMetadataCache>>,
    pub(crate) next_run_id: Arc<AtomicU64>,
}

struct ConnectionStreams {
    target: Arc<SessionTarget>,
    quota_updates: mpsc::UnboundedReceiver<QuotaSnapshot>,
    elicitations: Elicitations,
    updates: mpsc::UnboundedReceiver<SessionUpdate>,
    permissions: mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
}

static NEXT_ELICITATION_ID: AtomicU64 = AtomicU64::new(0);

struct PendingElicitation {
    responder: Responder<CreateElicitationResponse>,
    url_id: Option<String>,
}

struct Elicitations {
    requests: mpsc::UnboundedReceiver<(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    )>,
    completions: mpsc::UnboundedReceiver<CompleteElicitationNotification>,
    pending: HashMap<String, PendingElicitation>,
}

impl Elicitations {
    async fn forward(
        &mut self,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
        events: &mpsc::Sender<RunEvent>,
    ) -> bool {
        let id = NEXT_ELICITATION_ID
            .fetch_add(1, Ordering::Relaxed)
            .to_string();
        let Some(event) = from_acp_request(id.clone(), &request) else {
            let _ = responder.respond(CreateElicitationResponse::new(
                AcpElicitationAction::Decline,
            ));
            return true;
        };
        let url_id = match &request.mode {
            AcpElicitationMode::Url(url) => Some(url.elicitation_id.to_string()),
            _ => None,
        };
        self.pending
            .insert(id, PendingElicitation { responder, url_id });
        events
            .send(RunEvent::ElicitationRequired(event))
            .await
            .is_ok()
    }

    async fn respond(&mut self, response: ElicitationResponse, events: &mpsc::Sender<RunEvent>) {
        if let Some(pending) = self.pending.remove(&response.id) {
            let reply = to_acp_response(response.action, pending.url_id.is_some());
            let _ = pending.responder.respond(reply);
            let _ = events
                .send(RunEvent::ElicitationResolved { id: response.id })
                .await;
        }
    }

    async fn complete(
        &mut self,
        notification: CompleteElicitationNotification,
        events: &mpsc::Sender<RunEvent>,
    ) {
        let url_id = notification.elicitation_id.to_string();
        let id = self.pending.iter().find_map(|(id, pending)| {
            (pending.url_id.as_deref() == Some(url_id.as_str())).then(|| id.clone())
        });
        if let Some(id) = id {
            self.respond(
                ElicitationResponse {
                    id,
                    action: ElicitationAction::Accept(Default::default()),
                },
                events,
            )
            .await;
        }
    }

    async fn cancel(&mut self, events: &mpsc::Sender<RunEvent>) {
        for (id, pending) in self.pending.drain() {
            let _ = pending
                .responder
                .respond(CreateElicitationResponse::new(AcpElicitationAction::Cancel));
            let _ = events.send(RunEvent::ElicitationResolved { id }).await;
        }
    }
}

struct PendingApproval {
    responder: Responder<RequestPermissionResponse>,
    options: Vec<PermissionOption>,
}

struct SessionTarget {
    id: Mutex<Option<SessionId>>,
    accepting_updates: AtomicBool,
}

impl SessionTarget {
    fn new() -> Self {
        Self {
            id: Mutex::new(None),
            accepting_updates: AtomicBool::new(false),
        }
    }

    fn set_session(&self, session_id: SessionId) {
        *self.id.lock().expect("session target lock poisoned") = Some(session_id);
    }

    fn start_accepting(&self) {
        self.accepting_updates.store(true, Ordering::Release);
    }

    fn matches(&self, session_id: &SessionId) -> bool {
        self.accepting_updates.load(Ordering::Acquire)
            && self
                .id
                .lock()
                .expect("session target lock poisoned")
                .as_ref()
                .is_some_and(|current| current == session_id)
    }
}

pub(crate) fn spawn_session(
    transport: DynConnectTo<Client>,
    context: SessionContext,
    cwd: PathBuf,
    requested_thread_id: String,
) -> SessionHandle {
    let (event_tx, event_rx) = mpsc::channel(128);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();

    tokio::spawn(async move {
        run_session(
            transport,
            context,
            cwd,
            requested_thread_id,
            event_tx,
            cmd_rx,
            task_shutdown,
        )
        .await;
    });

    SessionHandle::new(event_rx, cmd_tx, shutdown)
}

async fn run_session(
    transport: DynConnectTo<Client>,
    context: SessionContext,
    cwd: PathBuf,
    requested_thread_id: String,
    events: mpsc::Sender<RunEvent>,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: CancellationToken,
) {
    let first_input = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = events.closed() => return,
            command = commands.recv() => match command {
                Some(SessionCommand::Prompt { input, ack }) => {
                    let _ = ack.send(Ok(()));
                    break input;
                }
                Some(SessionCommand::Close { done }) => {
                    let _ = done.send(());
                    return;
                }
                Some(_) => {}
                None => return,
            },
        }
    };

    if events
        .send(RunEvent::Status(AgentStatus::Starting))
        .await
        .is_err()
    {
        return;
    }
    if shutdown.is_cancelled() {
        let _ = events.send(RunEvent::Finished(RunOutcome::Cancelled)).await;
        return;
    }

    let (update_tx, update_rx) = mpsc::unbounded_channel::<SessionUpdate>();
    let (permission_tx, permission_rx) = mpsc::unbounded_channel::<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>();
    let target = Arc::new(SessionTarget::new());
    let (quota_tx, quota_rx) = mpsc::unbounded_channel();

    let notification_target = Arc::clone(&target);
    let notification_tx = update_tx.clone();
    let permission_target = Arc::clone(&target);
    let elicitation_target = Arc::clone(&target);
    let (elicitation_tx, elicitation_rx) = mpsc::unbounded_channel();
    let (completion_tx, completion_rx) = mpsc::unbounded_channel();

    let turn_active = Arc::new(AtomicBool::new(true));
    let turn_active_slot = Arc::clone(&turn_active);
    let events_clone = events.clone();

    let connection_result = Client
        .v1()
        .name("t2code")
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if notification_target.matches(&notification.session_id) {
                    let _ = notification_tx.send(notification.update);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            async move |notification: QuotaStatusUpdateNotification, _cx| {
                let _ = quota_tx.send(snapshot_from_notification(notification));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest,
                        responder: Responder<RequestPermissionResponse>,
                        _cx| {
                if permission_target.matches(&request.session_id) {
                    if permission_tx.send((request, responder)).is_err() {
                        return Ok(());
                    }
                    Ok(())
                } else {
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    ))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: CompleteElicitationNotification, _cx| {
                let _ = completion_tx.send(notification);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: CreateElicitationRequest,
                        responder: Responder<CreateElicitationResponse>,
                        _cx| {
                let accepted = match request.scope() {
                    ElicitationScope::Session(scope) => {
                        elicitation_target.matches(&scope.session_id)
                    }
                    ElicitationScope::Request(_) => {
                        elicitation_target.accepting_updates.load(Ordering::Acquire)
                    }
                    _ => false,
                };
                if accepted {
                    if let Err(error) = elicitation_tx.send((request, responder)) {
                        let _ = error
                            .0
                            .1
                            .respond(CreateElicitationResponse::new(AcpElicitationAction::Cancel));
                    }
                    Ok(())
                } else {
                    responder.respond(CreateElicitationResponse::new(AcpElicitationAction::Cancel))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |connection| {
            drive_session(
                connection,
                context,
                cwd,
                requested_thread_id,
                first_input,
                &events_clone,
                &turn_active_slot,
                ConnectionStreams {
                    target,
                    updates: update_rx,
                    quota_updates: quota_rx,
                    permissions: permission_rx,
                    elicitations: Elicitations {
                        requests: elicitation_rx,
                        completions: completion_rx,
                        pending: HashMap::new(),
                    },
                },
                commands,
                shutdown,
            )
            .await;
            Ok(())
        })
        .await;

    if turn_active.load(Ordering::Acquire) {
        let outcome = if let Err(error) = connection_result {
            RunOutcome::Failed(error::normalize(anyhow::Error::from(error)))
        } else {
            RunOutcome::Failed(HarnessError::Disconnected)
        };
        let _ = events.send(RunEvent::Finished(outcome)).await;
    }
}

enum StartupAbort {
    CancelTurn,
    Close(Option<tokio::sync::oneshot::Sender<()>>),
    EventsClosed,
}

async fn wait_startup_abort(
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    pending: &mut Vec<FollowUpRequest>,
    shutdown: &CancellationToken,
    events: &mpsc::Sender<RunEvent>,
) -> StartupAbort {
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return StartupAbort::Close(None),
            _ = events.closed() => return StartupAbort::EventsClosed,
            command = commands.recv() => match command {
                Some(SessionCommand::CancelTurn) => return StartupAbort::CancelTurn,
                Some(SessionCommand::Close { done }) => return StartupAbort::Close(Some(done)),
                Some(SessionCommand::Prompt { ack, .. }) => {
                    let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                }
                Some(SessionCommand::FollowUp(follow_up)) => pending.push(follow_up),
                Some(SessionCommand::Approval(_) | SessionCommand::Elicitation(_)) => {}
                None => return StartupAbort::Close(None),
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_session(
    connection: ConnectionTo<Agent>,
    context: SessionContext,
    cwd: PathBuf,
    requested_thread_id: String,
    first_input: PromptInput,
    events: &mpsc::Sender<RunEvent>,
    turn_active: &Arc<AtomicBool>,
    streams: ConnectionStreams,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: CancellationToken,
) {
    let ConnectionStreams {
        target,
        mut updates,
        mut permissions,
        mut quota_updates,
        mut elicitations,
    } = streams;

    let mut pending = Vec::new();
    let initialize = tokio::select! {
        result = initialize_connection(&connection, context.display_name) => match result {
            Ok(initialize) => initialize,
            Err(error) => {
                finish_turn(events, turn_active, RunOutcome::Failed(error::normalize(error))).await;
                return;
            }
        },
        abort = wait_startup_abort(&mut commands, &mut pending, &shutdown, events) => {
            match abort {
                StartupAbort::CancelTurn => {
                    finish_turn(events, turn_active, RunOutcome::Cancelled).await;
                }
                StartupAbort::Close(done) => {
                    finish_turn(events, turn_active, RunOutcome::Cancelled).await;
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                }
                StartupAbort::EventsClosed => {
                    turn_active.store(false, Ordering::Release);
                }
            }
            return;
        }
    };

    let is_turnless = context
        .pending_first_turn
        .lock()
        .expect("pending_first_turn lock poisoned")
        .contains(&requested_thread_id);

    let (session_id, mut config_options) = tokio::select! {
        result = open_session(
            &connection,
            &initialize,
            &cwd,
            &requested_thread_id,
            is_turnless,
            context.display_name,
        ) => match result {
            Ok(opened) => opened,
            Err(error) => {
                finish_turn(events, turn_active, RunOutcome::Failed(error::normalize(error))).await;
                return;
            }
        },
        abort = wait_startup_abort(&mut commands, &mut pending, &shutdown, events) => {
            match abort {
                StartupAbort::CancelTurn => {
                    finish_turn(events, turn_active, RunOutcome::Cancelled).await;
                }
                StartupAbort::Close(done) => {
                    finish_turn(events, turn_active, RunOutcome::Cancelled).await;
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                }
                StartupAbort::EventsClosed => {
                    turn_active.store(false, Ordering::Release);
                }
            }
            return;
        }
    };

    context
        .pending_first_turn
        .lock()
        .expect("pending_first_turn lock poisoned")
        .remove(&requested_thread_id);

    if session_id.0.as_ref() != requested_thread_id
        && events
            .send(RunEvent::ThreadIdChanged(session_id.to_string()))
            .await
            .is_err()
    {
        turn_active.store(false, Ordering::Release);
        close_session_if_supported(&connection, &initialize, session_id).await;
        return;
    }

    target.set_session(session_id.clone());
    target.start_accepting();

    let mut reducer = UpdateReducer::default();
    let mut next_approval_id = 0_u64;
    let mut pending_approvals = HashMap::<String, PendingApproval>::new();

    let mut state = run_turn(
        &connection,
        &initialize,
        &context,
        &session_id,
        &mut config_options,
        &mut reducer,
        &mut next_approval_id,
        &mut pending_approvals,
        &mut updates,
        &mut permissions,
        &mut quota_updates,
        &mut elicitations,
        &mut commands,
        events,
        turn_active,
        &shutdown,
        first_input,
        pending,
        false,
    )
    .await;

    let mut close_done = match state {
        TurnExit::KeepAlive => None,
        TurnExit::Shutdown(done) => {
            cancel_pending_approvals(&mut pending_approvals, events).await;
            close_session_if_supported(&connection, &initialize, session_id).await;
            if let Some(done) = done {
                let _ = done.send(());
            }
            return;
        }
    };

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = events.closed() => break,
            command = commands.recv() => match command {
                Some(SessionCommand::Prompt { input, ack }) => {
                    let _ = ack.send(Ok(()));
                    state = run_turn(
                        &connection,
                        &initialize,
                        &context,
                        &session_id,
                        &mut config_options,
                        &mut reducer,
                        &mut next_approval_id,
                        &mut pending_approvals,
                        &mut updates,
                        &mut permissions,
                        &mut quota_updates,
                        &mut elicitations,
                        &mut commands,
                        events,
                        turn_active,
                        &shutdown,
                        input,
                        Vec::new(),
                        true,
                    )
                    .await;
                    if let TurnExit::Shutdown(done) = state {
                        close_done = done;
                        break;
                    }
                }
                Some(SessionCommand::Elicitation(response)) => {
                    elicitations.respond(response, events).await;
                }
                Some(SessionCommand::Approval(response)) => {
                    if let Some(pending) = pending_approvals.remove(&response.id) {
                        let reply = permission_response(&pending.options, response.decision);
                        let _ = pending.responder.respond(reply);
                    }
                }
                Some(SessionCommand::FollowUp(follow_up)) => {
                    let _ = events.send(RunEvent::FollowUpRejected {
                        id: follow_up.id,
                        error: HarnessError::Other("no run is currently in progress".to_owned()),
                    }).await;
                }
                Some(SessionCommand::CancelTurn) => {
                    if connection.send_notification(CancelNotification::new(session_id.clone())).is_err() {
                        break;
                    }
                    elicitations.cancel(events).await;
                    cancel_pending_approvals(&mut pending_approvals, events).await;
                }
                Some(SessionCommand::Close { done }) => {
                    close_done = Some(done);
                    break;
                }
                None => break,
            },
            Some(snapshot) = quota_updates.recv() => {
                if events.send(RunEvent::QuotaUpdated(snapshot)).await.is_err() {
                    break;
                }
            }
            Some((request, responder)) = elicitations.requests.recv() => {
                if !elicitations.forward(request, responder, events).await {
                    break;
                }
            }
            Some(completion) = elicitations.completions.recv() => {
                elicitations.complete(completion, events).await;
            }
            update = updates.recv() => {
                let Some(update) = update else {
                    break;
                };
                for event in reducer.apply_live(update) {
                    if events.send(event).await.is_err() {
                        break;
                    }
                }
            }
            permission = permissions.recv() => {
                let Some((permission, responder)) = permission else {
                    break;
                };
                if !forward_permission(
                    permission,
                    responder,
                    &reducer,
                    &mut next_approval_id,
                    &mut pending_approvals,
                    events,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    elicitations.cancel(events).await;
    cancel_pending_approvals(&mut pending_approvals, events).await;
    close_session_if_supported(&connection, &initialize, session_id).await;
    if let Some(done) = close_done {
        let _ = done.send(());
    }
}

enum TurnExit {
    KeepAlive,
    Shutdown(Option<tokio::sync::oneshot::Sender<()>>),
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    context: &SessionContext,
    session_id: &SessionId,
    config_options: &mut Vec<SessionConfigOption>,
    reducer: &mut UpdateReducer,
    next_approval_id: &mut u64,
    pending_approvals: &mut HashMap<String, PendingApproval>,
    updates: &mut mpsc::UnboundedReceiver<SessionUpdate>,
    permissions: &mut mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
    quota_updates: &mut mpsc::UnboundedReceiver<QuotaSnapshot>,
    elicitations: &mut Elicitations,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    events: &mpsc::Sender<RunEvent>,
    turn_active: &Arc<AtomicBool>,
    shutdown: &CancellationToken,
    input: PromptInput,
    mut pending: Vec<FollowUpRequest>,
    emit_starting: bool,
) -> TurnExit {
    turn_active.store(true, Ordering::Release);

    if emit_starting {
        if events
            .send(RunEvent::Status(AgentStatus::Starting))
            .await
            .is_err()
        {
            turn_active.store(false, Ordering::Release);
            return TurnExit::Shutdown(None);
        }
        if shutdown.is_cancelled() {
            finish_turn(events, turn_active, RunOutcome::Cancelled).await;
            return TurnExit::Shutdown(None);
        }
    }

    let prompt_blocks = match build_prompt_blocks(
        input.prompt,
        input.images,
        initialize.agent_capabilities.prompt_capabilities.image,
        context.display_name,
    ) {
        Ok(blocks) => blocks,
        Err(error) => {
            finish_turn(
                events,
                turn_active,
                RunOutcome::Failed(error::normalize(error)),
            )
            .await;
            return TurnExit::KeepAlive;
        }
    };

    let current_options = config_options.clone();
    let applied_options = tokio::select! {
        result = async {
            let options = apply_model_settings(connection, session_id, current_options, &input.model_settings).await?;
            apply_session_config_overrides(connection, session_id, options, &context.session_configs).await
        } => match result {
            Ok(options) => options,
            Err(error) => {
                let normalized = error::normalize(error);
                let disconnected = matches!(normalized, HarnessError::Disconnected);
                finish_turn(events, turn_active, RunOutcome::Failed(normalized)).await;
                return if disconnected {
                    TurnExit::Shutdown(None)
                } else {
                    TurnExit::KeepAlive
                };
            }
        },
        abort = wait_startup_abort(commands, &mut pending, shutdown, events) => match abort {
            StartupAbort::CancelTurn => {
                finish_turn(events, turn_active, RunOutcome::Cancelled).await;
                return TurnExit::KeepAlive;
            }
            StartupAbort::Close(done) => {
                finish_turn(events, turn_active, RunOutcome::Cancelled).await;
                return TurnExit::Shutdown(done);
            }
            StartupAbort::EventsClosed => {
                turn_active.store(false, Ordering::Release);
                return TurnExit::Shutdown(None);
            }
        }
    };
    *config_options = applied_options;
    context
        .model_cache
        .lock()
        .expect("model_cache lock poisoned")
        .record_session(session_id.0.as_ref(), config_options, &input.model_settings);

    let run_id = context.next_run_id.fetch_add(1, Ordering::Relaxed) + 1;
    reducer.begin_run(run_id);
    if events
        .send(RunEvent::Status(AgentStatus::Working))
        .await
        .is_err()
    {
        reducer.finish_run();
        turn_active.store(false, Ordering::Release);
        return TurnExit::Shutdown(None);
    }

    let mut prompt_future = Box::pin(
        connection
            .send_request(PromptRequest::new(session_id.clone(), prompt_blocks))
            .block_task(),
    );

    let steer = |request| {
        Box::pin(send_steering(
            connection,
            initialize,
            session_id,
            context.display_name,
            request,
        ))
    };
    let mut steers: VecDeque<_> = pending.into_iter().map(steer).collect();
    let mut exit = TurnExit::KeepAlive;

    let mut received_quota_update = false;
    let run_result = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                elicitations.cancel(events).await;
                cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                exit = TurnExit::Shutdown(None);
                break Ok(RunOutcome::Cancelled);
            }
            _ = events.closed() => {
                elicitations.cancel(events).await;
                cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                exit = TurnExit::Shutdown(None);
                break Err(anyhow!("Run closed"));
            }
            command = commands.recv() => match command {
                Some(SessionCommand::CancelTurn) => {
                    elicitations.cancel(events).await;
                    cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                    break Ok(RunOutcome::Cancelled);
                }
                Some(SessionCommand::Close { done }) => {
                    elicitations.cancel(events).await;
                    cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                    exit = TurnExit::Shutdown(Some(done));
                    break Ok(RunOutcome::Cancelled);
                }
                Some(SessionCommand::Prompt { ack, .. }) => {
                    let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                }
                Some(SessionCommand::FollowUp(follow_up)) => steers.push_back(steer(follow_up)),
                Some(SessionCommand::Elicitation(response)) => {
                    elicitations.respond(response, events).await;
                }
                Some(SessionCommand::Approval(response)) => {
                    if let Some(pending) = pending_approvals.remove(&response.id) {
                        let reply = permission_response(&pending.options, response.decision);
                        if let Err(error) = pending.responder.respond(reply) {
                            exit = TurnExit::Shutdown(None);
                            break Err(error.into());
                        }
                    }
                }
                None => {
                    elicitations.cancel(events).await;
                    cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                    exit = TurnExit::Shutdown(None);
                    break Ok(RunOutcome::Cancelled);
                }
            },
            Some(snapshot) = quota_updates.recv() => {
                received_quota_update = true;
                if events.send(RunEvent::QuotaUpdated(snapshot)).await.is_err() {
                    exit = TurnExit::Shutdown(None);
                    break Err(anyhow!("Run closed"));
                }
            }
            Some((request, responder)) = elicitations.requests.recv() => {
                if !elicitations.forward(request, responder, events).await {
                    exit = TurnExit::Shutdown(None);
                    break Err(anyhow!("Run closed"));
                }
            }
            Some(completion) = elicitations.completions.recv() => {
                elicitations.complete(completion, events).await;
            }
            event = async { steers.front_mut().unwrap().await }, if !steers.is_empty() => {
                steers.pop_front();
                let _ = events.send(event).await;
            }
            update = updates.recv() => {
                let Some(update) = update else {
                    exit = TurnExit::Shutdown(None);
                    break Err(HarnessError::Disconnected.into());
                };
                for event in reducer.apply_live(update) {
                    if events.send(event).await.is_err() {
                        elicitations.cancel(events).await;
                        cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                        exit = TurnExit::Shutdown(None);
                        break;
                    }
                }
            }
            permission = permissions.recv() => {
                let Some((permission, responder)) = permission else {
                    exit = TurnExit::Shutdown(None);
                    break Err(HarnessError::Disconnected.into());
                };
                if !forward_permission(
                    permission,
                    responder,
                    reducer,
                    next_approval_id,
                    pending_approvals,
                    events,
                )
                .await
                {
                    elicitations.cancel(events).await;
                    cancel_active_turn(connection, session_id, pending_approvals, &mut prompt_future).await;
                    exit = TurnExit::Shutdown(None);
                    break Err(anyhow!("Run closed"));
                }
            }
            response = &mut prompt_future, if steers.is_empty() => {
                // Flush any updates queued before the prompt response arrived.
                while let Ok(snapshot) = quota_updates.try_recv() {
                    received_quota_update = true;
                    let _ = events.send(RunEvent::QuotaUpdated(snapshot)).await;
                }
                while let Ok(update) = updates.try_recv() {
                    for event in reducer.apply_live(update) {
                        if events.send(event).await.is_err() {
                            exit = TurnExit::Shutdown(None);
                            break;
                        }
                    }
                }
                break match response {
                    Ok(response) => match response.stop_reason {
                        StopReason::EndTurn
                        | StopReason::MaxTokens
                        | StopReason::MaxTurnRequests => Ok(RunOutcome::Succeeded),
                        StopReason::Cancelled => Ok(RunOutcome::Cancelled),
                        StopReason::Refusal => {
                            Err(anyhow!("{} refused to continue", context.display_name))
                        }
                        other => Err(anyhow!(
                            "{} stopped unexpectedly ({other:?})",
                            context.display_name
                        )),
                    },
                    Err(error) => Err(error.into()),
                };
            }
        }
    };

    elicitations.cancel(events).await;
    cancel_pending_approvals(pending_approvals, events).await;
    if !received_quota_update
        && matches!(exit, TurnExit::KeepAlive)
        && !matches!(&run_result, Ok(RunOutcome::Cancelled))
        && let Ok(Some(snapshot)) = fetch_quota_if_supported(
            connection,
            initialize,
            context.display_name,
            SHUTDOWN_TIMEOUT,
        )
        .await
    {
        let _ = events.send(RunEvent::QuotaUpdated(snapshot)).await;
    }
    reducer.finish_run();

    let outcome = match run_result {
        Ok(outcome) => outcome,
        Err(error) => {
            let normalized = error::normalize(error);
            if matches!(normalized, HarnessError::Disconnected) {
                exit = TurnExit::Shutdown(None);
            }
            RunOutcome::Failed(normalized)
        }
    };
    finish_turn(events, turn_active, outcome).await;
    exit
}

async fn send_steering(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    session_id: &SessionId,
    display_name: &str,
    request: FollowUpRequest,
) -> RunEvent {
    let FollowUpRequest { id, text, images } = request;
    let result: Result<()> = async {
        let supported = initialize
            .meta
            .as_ref()
            .and_then(|meta| meta.get("steering"))
            .and_then(|steering| steering.get("supported"))
            .and_then(serde_json::Value::as_bool);
        if supported != Some(true) {
            bail!("{display_name} does not support steering");
        }
        let blocks = build_prompt_blocks(
            text.clone(),
            images,
            initialize.agent_capabilities.prompt_capabilities.image,
            display_name,
        )?;
        let message = UntypedMessage::new(
            "_session/steering",
            serde_json::json!({
                "sessionId": session_id,
                "prompt": blocks,
                "_meta": {"steering": {"idleBehavior": "promptRequired"}}
            }),
        )?;
        let response = send_request(
            connection,
            message,
            || format!("{display_name} steering timed out"),
            || format!("could not steer {display_name}"),
        )
        .await?;
        match response["outcome"].as_str() {
            Some("injected") => Ok(()),
            Some("promptRequired") => bail!("no turn is accepting input"),
            Some("failed") => bail!("{display_name} failed to apply steering"),
            _ => bail!("unexpected {display_name} steering response: {response}"),
        }
    }
    .await;
    match result {
        Ok(()) => RunEvent::FollowUpAccepted { id, text },
        Err(error) => RunEvent::FollowUpRejected {
            id,
            error: error::normalize(error),
        },
    }
}

async fn forward_permission(
    permission: RequestPermissionRequest,
    responder: Responder<RequestPermissionResponse>,
    reducer: &UpdateReducer,
    next_approval_id: &mut u64,
    pending_approvals: &mut HashMap<String, PendingApproval>,
    events: &mpsc::Sender<RunEvent>,
) -> bool {
    let description = approval_description(
        &permission,
        reducer.tool_call(&permission.tool_call.tool_call_id),
    );
    *next_approval_id += 1;
    let id = next_approval_id.to_string();
    pending_approvals.insert(
        id.clone(),
        PendingApproval {
            responder,
            options: permission.options,
        },
    );
    if events
        .send(RunEvent::ApprovalRequired(ApprovalRequest {
            id: id.clone(),
            description,
        }))
        .await
        .is_err()
    {
        if let Some(pending) = pending_approvals.remove(&id) {
            let _ = pending.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }
        return false;
    }
    true
}

async fn finish_turn(
    events: &mpsc::Sender<RunEvent>,
    turn_active: &Arc<AtomicBool>,
    outcome: RunOutcome,
) {
    turn_active.store(false, Ordering::Release);
    let _ = events.send(RunEvent::Finished(outcome)).await;
}

async fn cancel_pending_approvals(
    pending_approvals: &mut HashMap<String, PendingApproval>,
    events: &mpsc::Sender<RunEvent>,
) {
    for (id, pending) in pending_approvals.drain() {
        let _ = pending.responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
        let _ = events.send(RunEvent::ApprovalResolved { id }).await;
    }
}

async fn open_session(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    cwd: &Path,
    requested_thread_id: &str,
    is_turnless: bool,
    display_name: &str,
) -> Result<(SessionId, Vec<SessionConfigOption>)> {
    if !requested_thread_id.is_empty() {
        if initialize
            .agent_capabilities
            .session_capabilities
            .resume
            .is_some()
        {
            match send_request_raw(
                connection,
                ResumeSessionRequest::new(requested_thread_id.to_owned(), cwd.to_path_buf()),
                REQUEST_TIMEOUT,
                || format!("{display_name} session resume timed out"),
            )
            .await?
            {
                Ok(response) => {
                    return Ok((
                        SessionId::new(requested_thread_id.to_owned()),
                        response.config_options.unwrap_or_default(),
                    ));
                }
                Err(error)
                    if is_not_found(&error) || (is_turnless && !is_fatal_session_error(&error)) => {
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not resume {display_name} session"));
                }
            }
        } else if initialize.agent_capabilities.load_session {
            match send_request_raw(
                connection,
                LoadSessionRequest::new(requested_thread_id.to_owned(), cwd.to_path_buf()),
                REQUEST_TIMEOUT,
                || format!("{display_name} session load timed out"),
            )
            .await?
            {
                Ok(response) => {
                    return Ok((
                        SessionId::new(requested_thread_id.to_owned()),
                        response.config_options.unwrap_or_default(),
                    ));
                }
                Err(error)
                    if is_not_found(&error) || (is_turnless && !is_fatal_session_error(&error)) => {
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not load {display_name} session"));
                }
            }
        }
    }

    let response = send_request(
        connection,
        NewSessionRequest::new(cwd.to_path_buf()),
        || format!("{display_name} session creation timed out"),
        || format!("could not create {display_name} session"),
    )
    .await?;

    Ok((
        response.session_id,
        response.config_options.unwrap_or_default(),
    ))
}

fn build_prompt_blocks(
    prompt: String,
    images: Vec<PromptImage>,
    supports_images: bool,
    display_name: &str,
) -> Result<Vec<ContentBlock>> {
    if !images.is_empty() && !supports_images {
        bail!("{display_name} does not support image inputs");
    }

    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !prompt.is_empty() || images.is_empty() {
        blocks.push(ContentBlock::Text(TextContent::new(prompt)));
    }
    for image in images {
        blocks.push(ContentBlock::Image(ImageContent::new(
            BASE64_STANDARD.encode(image.data.as_ref()),
            image.mime_type,
        )));
    }
    Ok(blocks)
}

async fn cancel_active_turn<F>(
    connection: &ConnectionTo<Agent>,
    session_id: &SessionId,
    pending_approvals: &mut HashMap<String, PendingApproval>,
    prompt_future: &mut F,
) where
    F: std::future::Future + Unpin,
{
    let _ = connection.send_notification(CancelNotification::new(session_id.clone()));
    for (_, pending) in pending_approvals.drain() {
        let _ = pending.responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }
    let _ = timeout(SHUTDOWN_TIMEOUT, prompt_future).await;
}
