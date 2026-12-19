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
            ElicitationScope, ForkSessionRequest, ImageContent, InitializeResponse,
            LoadSessionRequest, Meta, NewSessionRequest, PermissionOption, PermissionOptionKind,
            PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
            RequestPermissionResponse, ResumeSessionRequest, SessionConfigOption, SessionId,
            SessionNotification, SessionUpdate, StopReason, TextContent,
        },
    },
};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use t2code_harness::{
    AgentStatus, ApprovalRequest, ElicitationAction, ElicitationMode, ElicitationRequest,
    ElicitationResponse, HarnessError, ModelSettings, PromptImage, PromptInput, RunEvent,
    RunOutcome, SessionCommand, SessionHandle, SteerRequest,
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{
    ElicitationHooks, ModelMetadataCache, PermissionModeConfig,
    activity::{approval_description, permission_response},
    connection::{
        REQUEST_TIMEOUT, SHUTDOWN_TIMEOUT, close_session_if_supported, initialize_connection,
        send_request, send_request_raw,
    },
    elicitation::{from_acp_request, to_acp_response},
    error::{self, is_fatal_session_error, is_not_found},
    models::{apply_model_settings, apply_permission_mode, apply_session_config_overrides},
    transcript::UpdateReducer,
};

pub(crate) struct SessionContext {
    pub(crate) elicitation_hooks: Option<ElicitationHooks>,
    pub(crate) display_name: &'static str,
    pub(crate) client_meta: Option<Meta>,
    pub(crate) permission_modes: Option<PermissionModeConfig>,
    pub(crate) session_configs: Vec<(String, String)>,
    pub(crate) pending_first_turn: Arc<Mutex<HashSet<String>>>,
    pub(crate) model_cache: Arc<Mutex<ModelMetadataCache>>,
    pub(crate) next_run_id: Arc<AtomicU64>,
    pub(crate) hidden_tool_call_id_prefixes: Vec<String>,
}

struct ConnectionStreams {
    target: Arc<SessionTarget>,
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
    request: ElicitationRequest,
}

struct Elicitations {
    hooks: Option<ElicitationHooks>,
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
        let Some(mut event) = from_acp_request(id.clone(), &request) else {
            let _ = responder.respond(CreateElicitationResponse::new(
                AcpElicitationAction::Decline,
            ));
            return true;
        };
        if let Some(hooks) = self.hooks {
            let options = (hooks.request_options)(&request, &event);
            event.blocks_turn = options.blocks_turn;
            if let ElicitationMode::Form(form) = &mut event.mode {
                form.custom_answers = options.custom_answers;
            }
        }
        let url_id = match &request.mode {
            AcpElicitationMode::Url(url) => Some(url.elicitation_id.to_string()),
            _ => None,
        };
        self.pending.insert(
            id,
            PendingElicitation {
                responder,
                url_id,
                request: event.clone(),
            },
        );
        events
            .send(RunEvent::ElicitationRequired(event))
            .await
            .is_ok()
    }

    async fn respond(&mut self, response: ElicitationResponse, events: &mpsc::Sender<RunEvent>) {
        if let Some(pending) = self.pending.remove(&response.id) {
            let text = self
                .hooks
                .and_then(|hooks| (hooks.reply_text)(&pending.request, &response.action));
            let reply = to_acp_response(response.action, pending.url_id.is_some());
            if pending.responder.respond(reply).is_ok()
                && let Some(text) = text
            {
                let _ = events
                    .send(RunEvent::UserMessage {
                        text,
                        images: Vec::new(),
                    })
                    .await;
            }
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

    SessionHandle::new(event_rx, cmd_tx, shutdown).with_steering(true)
}

async fn run_session(
    transport: DynConnectTo<Client>,
    context: SessionContext,
    cwd: PathBuf,
    requested_thread_id: String,
    events: mpsc::Sender<RunEvent>,
    commands: mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: CancellationToken,
) {
    let (update_tx, update_rx) = mpsc::unbounded_channel::<SessionUpdate>();
    let (permission_tx, permission_rx) = mpsc::unbounded_channel::<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>();
    let target = Arc::new(SessionTarget::new());

    let notification_target = Arc::clone(&target);
    let notification_tx = update_tx.clone();
    let permission_target = Arc::clone(&target);
    let elicitation_target = Arc::clone(&target);
    let (elicitation_tx, elicitation_rx) = mpsc::unbounded_channel();
    let (completion_tx, completion_rx) = mpsc::unbounded_channel();

    let turn_active = Arc::new(AtomicBool::new(false));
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
            let hooks = context.elicitation_hooks;
            drive_session(
                connection,
                context,
                cwd,
                requested_thread_id,
                &events_clone,
                &turn_active_slot,
                ConnectionStreams {
                    target,
                    updates: update_rx,
                    permissions: permission_rx,
                    elicitations: Elicitations {
                        hooks,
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

/// Commands that arrive while the session opens, kept until it can answer them.
#[derive(Default)]
struct StartupQueue {
    prompts: VecDeque<PromptInput>,
    forks: VecDeque<tokio::sync::oneshot::Sender<Result<String>>>,
}

impl StartupQueue {
    fn fail(&mut self, error: &anyhow::Error) {
        let message = format!("{error:#}");
        for ack in self.forks.drain(..) {
            let _ = ack.send(Err(anyhow!("{message}")));
        }
    }
}

async fn wait_startup_abort(
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    mut queue: Option<&mut StartupQueue>,
    pending_steers: &mut Vec<SteerRequest>,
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
                Some(SessionCommand::Prompt { input, ack }) => {
                    if let Some(queue) = queue.as_mut() {
                        let _ = ack.send(Ok(()));
                        queue.prompts.push_back(input);
                    } else {
                        let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                    }
                }
                Some(SessionCommand::Fork { ack }) => {
                    if let Some(queue) = queue.as_mut() {
                        queue.forks.push_back(ack);
                    } else {
                        let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                    }
                }
                Some(SessionCommand::Steer(steer_request)) => pending_steers.push(steer_request),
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
        mut elicitations,
    } = streams;

    let mut startup = StartupQueue::default();
    let mut pending_steers = Vec::new();
    let initialize = tokio::select! {
        result = initialize_connection(&connection, context.display_name, context.client_meta.clone()) => match result {
            Ok(initialize) => initialize,
            Err(error) => {
                startup.fail(&error);
                fail_queued_commands(&mut commands, &error).await;
                finish_turn(events, turn_active, RunOutcome::Failed(error::normalize(error))).await;
                return;
            }
        },
        abort = wait_startup_abort(
            &mut commands,
            Some(&mut startup),
            &mut pending_steers,
            &shutdown,
            events,
        ) => {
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
                startup.fail(&error);
                fail_queued_commands(&mut commands, &error).await;
                finish_turn(events, turn_active, RunOutcome::Failed(error::normalize(error))).await;
                return;
            }
        },
        abort = wait_startup_abort(
            &mut commands,
            Some(&mut startup),
            &mut pending_steers,
            &shutdown,
            events,
        ) => {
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
    for prefix in &context.hidden_tool_call_id_prefixes {
        reducer.hide_tool_call_id_prefix(prefix.clone());
    }
    let mut next_approval_id = 0_u64;
    let mut pending_approvals = HashMap::<String, PendingApproval>::new();

    let mut close_done = None;

    'session: loop {
        // Forks and prompts that arrived while the session was opening run first, in order.
        if let Some(ack) = startup.forks.pop_front() {
            let _ =
                ack.send(fork_session(&connection, &context, &initialize, &session_id, &cwd).await);
            continue;
        }
        let queued = startup
            .prompts
            .pop_front()
            .map(|input| SessionCommand::Prompt {
                input,
                ack: tokio::sync::oneshot::channel().0,
            });

        let command = match queued {
            Some(command) => Some(command),
            None => {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = events.closed() => break,
                    command = commands.recv() => command,
                    Some((request, responder)) = elicitations.requests.recv() => {
                        if !elicitations.forward(request, responder, events).await {
                            break;
                        }
                        continue;
                    }
                    Some(completion) = elicitations.completions.recv() => {
                        elicitations.complete(completion, events).await;
                        continue;
                    }
                    update = updates.recv() => {
                        let Some(update) = update else {
                            break;
                        };
                        for event in reducer.apply_live(update) {
                            if events.send(event).await.is_err() {
                                break 'session;
                            }
                        }
                        continue;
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
                        continue;
                    }
                }
            }
        };

        match command {
            Some(SessionCommand::Prompt { input, ack }) => {
                let _ = ack.send(Ok(()));
                let state = run_turn(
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
                    &mut elicitations,
                    &mut commands,
                    events,
                    turn_active,
                    &shutdown,
                    input,
                    std::mem::take(&mut pending_steers),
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
            Some(SessionCommand::Steer(steer_request)) => {
                let _ = events
                    .send(RunEvent::SteerRejected {
                        id: steer_request.id,
                        error: HarnessError::Other("no run is currently in progress".to_owned()),
                    })
                    .await;
            }
            Some(SessionCommand::CancelTurn) => {
                if connection
                    .send_notification(CancelNotification::new(session_id.clone()))
                    .is_err()
                {
                    break;
                }
                elicitations.cancel(events).await;
                cancel_pending_approvals(&mut pending_approvals, events).await;
            }
            Some(SessionCommand::Fork { ack }) => {
                let _ = ack.send(
                    fork_session(&connection, &context, &initialize, &session_id, &cwd).await,
                );
            }
            Some(SessionCommand::Close { done }) => {
                close_done = Some(done);
                break;
            }
            None => break,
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
    elicitations: &mut Elicitations,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    events: &mpsc::Sender<RunEvent>,
    turn_active: &Arc<AtomicBool>,
    shutdown: &CancellationToken,
    input: PromptInput,
    mut pending: Vec<SteerRequest>,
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

    let permission_mode = input.permission_mode;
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
            let options = apply_permission_mode(connection, session_id, options, context.permission_modes, permission_mode).await?;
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
        abort = wait_startup_abort(commands, None, &mut pending, shutdown, events) => match abort {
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

    let run_result = 'turn: loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                elicitations.cancel(events).await;
                cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                exit = TurnExit::Shutdown(None);
                break Ok(RunOutcome::Cancelled);
            }
            _ = events.closed() => {
                elicitations.cancel(events).await;
                cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                exit = TurnExit::Shutdown(None);
                break Err(anyhow!("Run closed"));
            }
            command = commands.recv() => match command {
                Some(SessionCommand::CancelTurn) => {
                    elicitations.cancel(events).await;
                    cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                    break Ok(RunOutcome::Cancelled);
                }
                Some(SessionCommand::Close { done }) => {
                    elicitations.cancel(events).await;
                    cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                    exit = TurnExit::Shutdown(Some(done));
                    break Ok(RunOutcome::Cancelled);
                }
                Some(SessionCommand::Prompt { ack, .. }) => {
                    let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                }
                Some(SessionCommand::Steer(steer_request)) => steers.push_back(steer(steer_request)),
                Some(SessionCommand::Fork { ack }) => {
                    let _ = ack.send(Err(HarnessError::ThreadBusy.into()));
                }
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
                    cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                    exit = TurnExit::Shutdown(None);
                    break Ok(RunOutcome::Cancelled);
                }
            },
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
                        cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                        exit = TurnExit::Shutdown(None);
                        break 'turn Err(anyhow!("Run closed"));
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
                    cancel_active_turn(connection, session_id, pending_approvals, events, &mut prompt_future).await;
                    exit = TurnExit::Shutdown(None);
                    break Err(anyhow!("Run closed"));
                }
            }
            response = &mut prompt_future, if steers.is_empty() => {
                // Flush any updates queued before the prompt response arrived.
                'flush: while let Ok(update) = updates.try_recv() {
                    for event in reducer.apply_live(update) {
                        if events.send(event).await.is_err() {
                            exit = TurnExit::Shutdown(None);
                            break 'flush;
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
    for event in reducer.finish_run() {
        let _ = events.send(event).await;
    }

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
    request: SteerRequest,
) -> RunEvent {
    let SteerRequest { id, text, images } = request;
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
        Ok(()) => RunEvent::SteerAccepted { id, text },
        Err(error) => RunEvent::SteerRejected {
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
    let can_allow_for_session = permission
        .options
        .iter()
        .any(|option| option.kind == PermissionOptionKind::AllowAlways);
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
            can_allow_for_session,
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

/// Answers the commands that were queued while the session was opening, so their callers see why
/// the session never became usable instead of a closed channel.
async fn fail_queued_commands(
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

/// Forks the session this connection holds and detaches the fork, so the caller can load it.
async fn fork_session(
    connection: &ConnectionTo<Agent>,
    context: &SessionContext,
    initialize: &InitializeResponse,
    session_id: &SessionId,
    cwd: &Path,
) -> Result<String> {
    if initialize
        .agent_capabilities
        .session_capabilities
        .fork
        .is_none()
    {
        bail!("{} does not support forking sessions", context.display_name);
    }

    let response = send_request(
        connection,
        ForkSessionRequest::new(session_id.clone(), cwd.to_path_buf()),
        || format!("{} session forking timed out", context.display_name),
        || format!("could not fork {} session", context.display_name),
    )
    .await?;

    if let Some(options) = &response.config_options {
        context
            .model_cache
            .lock()
            .expect("model_cache lock poisoned")
            .record_session(
                response.session_id.0.as_ref(),
                options,
                &ModelSettings::default(),
            );
    }

    close_session_if_supported(connection, initialize, response.session_id.clone()).await;

    Ok(response.session_id.to_string())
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
    events: &mpsc::Sender<RunEvent>,
    prompt_future: &mut F,
) where
    F: std::future::Future + Unpin,
{
    let _ = connection.send_notification(CancelNotification::new(session_id.clone()));
    cancel_pending_approvals(pending_approvals, events).await;
    let _ = timeout(SHUTDOWN_TIMEOUT, prompt_future).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::{
        Channel,
        schema::ProtocolVersion,
        v1::schema::{
            AgentCapabilities, ContentChunk, InitializeRequest, NewSessionResponse, PromptResponse,
        },
    };
    use std::time::Duration;
    use tokio::sync::Notify;

    fn test_context() -> SessionContext {
        SessionContext {
            elicitation_hooks: None,
            display_name: "MockACP",
            client_meta: None,
            permission_modes: None,
            session_configs: Vec::new(),
            pending_first_turn: Arc::default(),
            model_cache: Arc::default(),
            next_run_id: Arc::default(),
            hidden_tool_call_id_prefixes: Vec::new(),
        }
    }

    #[tokio::test]
    async fn exits_turn_cleanly_when_event_channel_closes_mid_update() {
        let (client_channel, agent_channel) = Channel::duplex();
        let cancel_notify = Arc::new(Notify::new());
        let prompt_cancel = Arc::clone(&cancel_notify);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancelled);
        let send_updates = Arc::new(Notify::new());
        let prompt_send_updates = Arc::clone(&send_updates);

        tokio::spawn(async move {
            let _ = Agent
                .v1()
                .on_receive_request(
                    async move |_req: InitializeRequest, responder, _cx| {
                        responder.respond(
                            InitializeResponse::new(ProtocolVersion::V1)
                                .agent_capabilities(AgentCapabilities::new()),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest, responder, _cx| {
                        responder.respond(NewSessionResponse::new("sess-1"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_notification(
                    async move |_notif: CancelNotification, _cx| {
                        cancel_flag.store(true, Ordering::SeqCst);
                        cancel_notify.notify_one();
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest, responder, cx| {
                        let cancel_notify = Arc::clone(&prompt_cancel);
                        let send_updates = Arc::clone(&prompt_send_updates);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            send_updates.notified().await;
                            // First update fills the capacity-1 event channel; the second emits two
                            // events (closing the thought + text delta) and parks on `events.send`.
                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new("Thinking...")),
                                )),
                            ))?;
                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::AgentMessageChunk(
                                    ContentChunk::new(ContentBlock::Text(TextContent::new(
                                        "Answer",
                                    )))
                                    .message_id("msg-1"),
                                ),
                            ))?;
                            cancel_notify.notified().await;
                            responder.respond(PromptResponse::new(StopReason::Cancelled))
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_channel)
                .await;
        });

        let (event_tx, mut event_rx) = mpsc::channel(1);
        let event_tx_probe = event_tx.clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();

        let session_task = tokio::spawn(run_session(
            DynConnectTo::new(client_channel),
            test_context(),
            PathBuf::from("."),
            "sess-1".to_owned(),
            event_tx,
            cmd_rx,
            shutdown,
        ));

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(SessionCommand::Prompt {
                input: PromptInput {
                    prompt: "Hello".to_owned(),
                    images: Vec::new(),
                    model_settings: ModelSettings::default(),
                    permission_mode: t2code_harness::PermissionMode::Auto,
                },
                ack: ack_tx,
            })
            .unwrap();
        ack_rx.await.unwrap().unwrap();

        assert!(matches!(
            event_rx.recv().await,
            Some(RunEvent::Status(AgentStatus::Starting))
        ));
        assert!(matches!(
            event_rx.recv().await,
            Some(RunEvent::Status(AgentStatus::Working))
        ));

        send_updates.notify_one();

        // Wait until the first event fills the channel and `run_turn` reaches `events.send`.
        timeout(Duration::from_secs(2), async {
            while event_tx_probe.capacity() > 0 {
                tokio::task::yield_now().await;
            }
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for event channel to fill");

        // Closing the receiver must exit `run_turn` cleanly without polling `prompt_future` twice.
        drop(event_rx);

        let join_result = timeout(Duration::from_secs(2), session_task)
            .await
            .expect("session task hung after event channel closed");
        assert!(
            join_result.is_ok(),
            "session task panicked after event channel closed: {join_result:?}"
        );
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn exits_idle_session_cleanly_when_event_channel_closes_mid_update() {
        let (client_channel, agent_channel) = Channel::duplex();
        let send_updates = Arc::new(Notify::new());
        let new_send_updates = Arc::clone(&send_updates);
        let closed = Arc::new(AtomicBool::new(false));
        let close_flag = Arc::clone(&closed);

        tokio::spawn(async move {
            use agent_client_protocol::v1::schema::{
                CloseSessionRequest, CloseSessionResponse, SessionCapabilities,
                SessionCloseCapabilities,
            };
            let _ = Agent
                .v1()
                .on_receive_request(
                    async move |_req: InitializeRequest, responder, _cx| {
                        responder.respond(
                            InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(
                                AgentCapabilities::new().session_capabilities(
                                    SessionCapabilities::new()
                                        .close(SessionCloseCapabilities::new()),
                                ),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest, responder, cx| {
                        let send_updates = Arc::clone(&new_send_updates);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            send_updates.notified().await;
                            connection.send_notification(SessionNotification::new(
                                "sess-1",
                                SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new("Background thinking...")),
                                )),
                            ))?;
                            connection.send_notification(SessionNotification::new(
                                "sess-1",
                                SessionUpdate::AgentMessageChunk(
                                    ContentChunk::new(ContentBlock::Text(TextContent::new(
                                        "Background done",
                                    )))
                                    .message_id("bg-msg-1"),
                                ),
                            ))
                        })?;
                        responder.respond(NewSessionResponse::new("sess-1"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest, responder, _cx| {
                        close_flag.store(true, Ordering::SeqCst);
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_channel)
                .await;
        });

        let (event_tx, event_rx) = mpsc::channel(1);
        let event_tx_probe = event_tx.clone();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();

        let session_task = tokio::spawn(run_session(
            DynConnectTo::new(client_channel),
            test_context(),
            PathBuf::from("."),
            "sess-1".to_owned(),
            event_tx,
            cmd_rx,
            shutdown,
        ));

        send_updates.notify_one();

        timeout(Duration::from_secs(2), async {
            while event_tx_probe.capacity() > 0 {
                tokio::task::yield_now().await;
            }
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for event channel to fill");

        drop(event_rx);

        let join_result = timeout(Duration::from_secs(2), session_task)
            .await
            .expect("idle session task hung after event channel closed");
        assert!(
            join_result.is_ok(),
            "idle session task panicked after event channel closed: {join_result:?}"
        );
        assert!(closed.load(Ordering::SeqCst));
    }
}
