use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_client_protocol::{
    Agent, Client, DynConnectTo,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, ContentBlock, ImageContent, InitializeResponse, LoadSessionRequest,
            NewSessionRequest, PermissionOption, PromptRequest, RequestPermissionOutcome,
            RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
            SessionConfigOption, SessionId, SessionNotification, SessionUpdate, StopReason,
            TextContent,
        },
    },
};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use t2code_harness::{
    AgentStatus, ApprovalRequest, ApprovalResponse, FollowUpRequest, HarnessError, PromptImage,
    RunEvent, RunOutcome, RunRequest,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelMetadataCache,
    activity::{approval_description, permission_response},
    connection::{
        REQUEST_TIMEOUT, SHUTDOWN_TIMEOUT, close_session_if_supported, initialize_connection,
        send_request, send_request_raw,
    },
    error::{self, is_fatal_session_error, is_not_found},
    models::{apply_model_settings, apply_session_config_overrides},
    transcript::UpdateReducer,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SessionKey {
    pub(crate) cwd: PathBuf,
    pub(crate) thread_id: String,
}

#[derive(Clone)]
pub(crate) struct LiveSessionHandle {
    commands: mpsc::UnboundedSender<SessionCommand>,
    shutdown: CancellationToken,
}

impl LiveSessionHandle {
    pub(crate) fn send(
        &self,
        command: SessionCommand,
    ) -> std::result::Result<(), mpsc::error::SendError<SessionCommand>> {
        self.commands.send(command)
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    fn same_session(&self, other: &Self) -> bool {
        self.commands.same_channel(&other.commands)
    }
}

#[derive(Default)]
pub(crate) struct SessionPool {
    sessions: Mutex<HashMap<SessionKey, LiveSessionHandle>>,
}

impl SessionPool {
    pub(crate) fn get(&self, key: &SessionKey) -> Option<LiveSessionHandle> {
        self.sessions
            .lock()
            .expect("session pool lock poisoned")
            .get(key)
            .cloned()
    }

    pub(crate) fn insert(&self, key: SessionKey, handle: LiveSessionHandle) {
        if key.thread_id.is_empty() {
            return;
        }
        self.sessions
            .lock()
            .expect("session pool lock poisoned")
            .insert(key, handle);
    }

    pub(crate) fn rekey(
        &self,
        old_key: &SessionKey,
        new_key: SessionKey,
        handle: &LiveSessionHandle,
    ) {
        let mut sessions = self.sessions.lock().expect("session pool lock poisoned");
        if sessions
            .get(old_key)
            .is_some_and(|existing| existing.same_session(handle))
        {
            sessions.remove(old_key);
        }
        if !new_key.thread_id.is_empty() {
            sessions.insert(new_key, handle.clone());
        }
    }

    pub(crate) fn remove_if_same(&self, key: &SessionKey, handle: &LiveSessionHandle) {
        let mut sessions = self.sessions.lock().expect("session pool lock poisoned");
        if sessions
            .get(key)
            .is_some_and(|existing| existing.same_session(handle))
        {
            sessions.remove(key);
        }
    }

    pub(crate) fn remove(&self, key: &SessionKey) -> Option<LiveSessionHandle> {
        let mut sessions = self.sessions.lock().expect("session pool lock poisoned");
        if let Some(handle) = sessions.remove(key) {
            return Some(handle);
        }
        let fallback = sessions
            .keys()
            .find(|existing| existing.thread_id == key.thread_id)
            .cloned()?;
        sessions.remove(&fallback)
    }
}

impl Drop for SessionPool {
    fn drop(&mut self) {
        if let Ok(mut sessions) = self.sessions.lock() {
            for (_, handle) in sessions.drain() {
                handle.shutdown();
            }
        }
    }
}

pub(crate) enum SessionCommand {
    RunPrompt(Box<PromptJob>),
    Subscribe {
        events: mpsc::Sender<RunEvent>,
        approvals: mpsc::Receiver<ApprovalResponse>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
}

pub(crate) struct PromptJob {
    pub(crate) run_id: u64,
    pub(crate) request: RunRequest,
    pub(crate) events: mpsc::Sender<RunEvent>,
    pub(crate) approvals: mpsc::Receiver<ApprovalResponse>,
    pub(crate) follow_ups: mpsc::Receiver<FollowUpRequest>,
    pub(crate) cancel: CancellationToken,
}

pub(crate) struct LiveSessionContext {
    pub(crate) display_name: &'static str,
    pub(crate) session_configs: Vec<(String, String)>,
    pub(crate) pending_first_turn: Arc<Mutex<HashSet<String>>>,
    pub(crate) model_cache: Arc<Mutex<ModelMetadataCache>>,
    pub(crate) sessions: Arc<SessionPool>,
}

struct ConnectionStreams {
    target: Arc<SessionTarget>,
    updates: mpsc::UnboundedReceiver<SessionUpdate>,
    permissions: mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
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

struct SessionRegistrationGuard {
    sessions: Arc<SessionPool>,
    key: Arc<Mutex<SessionKey>>,
    handle: LiveSessionHandle,
}

impl Drop for SessionRegistrationGuard {
    fn drop(&mut self) {
        if let Ok(key) = self.key.lock() {
            self.sessions.remove_if_same(&key, &self.handle);
        }
    }
}

pub(crate) fn spawn_live_session(
    transport: DynConnectTo<Client>,
    context: LiveSessionContext,
    initial_key: SessionKey,
    first_job: PromptJob,
) -> LiveSessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let handle = LiveSessionHandle {
        commands: cmd_tx,
        shutdown: shutdown.clone(),
    };
    let _ = handle.send(SessionCommand::RunPrompt(Box::new(first_job)));
    context.sessions.insert(initial_key.clone(), handle.clone());

    let task_handle = handle.clone();
    tokio::spawn(async move {
        run_live_session(
            transport,
            context,
            initial_key,
            task_handle,
            cmd_rx,
            shutdown,
        )
        .await;
    });

    handle
}

pub(crate) async fn close_live_session(handle: LiveSessionHandle) {
    let (done_tx, done_rx) = oneshot::channel();
    if handle
        .send(SessionCommand::Close { done: done_tx })
        .is_err()
    {
        handle.shutdown();
        return;
    }
    if timeout(SHUTDOWN_TIMEOUT, done_rx).await.is_err() {
        handle.shutdown();
    }
}

async fn run_live_session(
    transport: DynConnectTo<Client>,
    context: LiveSessionContext,
    initial_key: SessionKey,
    handle: LiveSessionHandle,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: CancellationToken,
) {
    let current_key = Arc::new(Mutex::new(initial_key.clone()));
    let _guard = SessionRegistrationGuard {
        sessions: Arc::clone(&context.sessions),
        key: Arc::clone(&current_key),
        handle: handle.clone(),
    };

    let mut background_events: Option<mpsc::Sender<RunEvent>> = None;
    let mut background_approvals: Option<mpsc::Receiver<ApprovalResponse>> = None;

    let first_job = loop {
        match commands.recv().await {
            Some(SessionCommand::RunPrompt(job)) => break *job,
            Some(SessionCommand::Subscribe { events, approvals }) => {
                background_events = Some(events);
                background_approvals = Some(approvals);
            }
            Some(SessionCommand::Close { done }) => {
                let _ = done.send(());
                return;
            }
            None => return,
        }
    };

    if first_job
        .events
        .send(RunEvent::Status(AgentStatus::Starting))
        .await
        .is_err()
    {
        return;
    }
    if first_job.cancel.is_cancelled() || shutdown.is_cancelled() {
        let _ = first_job
            .events
            .send(RunEvent::Finished(RunOutcome::Cancelled))
            .await;
        return;
    }

    let (update_tx, update_rx) = mpsc::unbounded_channel::<SessionUpdate>();
    let (permission_tx, permission_rx) = mpsc::unbounded_channel::<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>();
    let target = Arc::new(SessionTarget::new());

    let notification_target = Arc::clone(&target);
    let notification_tx = update_tx.clone();
    let permission_target = Arc::clone(&target);

    let first_job_cancel = first_job.cancel.clone();
    let first_job_finished = Arc::new(AtomicBool::new(false));
    let first_job_finished_slot = Arc::clone(&first_job_finished);
    let active_turn_events: Arc<Mutex<Option<mpsc::Sender<RunEvent>>>> =
        Arc::new(Mutex::new(Some(first_job.events.clone())));
    let active_turn_events_slot = Arc::clone(&active_turn_events);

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
        .connect_with(transport, async move |connection| {
            drive_live_connection(
                connection,
                context,
                initial_key,
                current_key,
                handle,
                first_job,
                first_job_finished_slot,
                active_turn_events_slot,
                ConnectionStreams {
                    target,
                    updates: update_rx,
                    permissions: permission_rx,
                },
                commands,
                background_events,
                background_approvals,
                shutdown,
            )
            .await;
            Ok(())
        })
        .await;

    let pending_events = active_turn_events
        .lock()
        .expect("active turn events lock poisoned")
        .take();
    if let Some(events) = pending_events {
        let outcome =
            if !first_job_finished.load(Ordering::Acquire) && first_job_cancel.is_cancelled() {
                RunOutcome::Cancelled
            } else if let Err(error) = connection_result {
                RunOutcome::Failed(error::normalize(anyhow::Error::from(error)))
            } else {
                RunOutcome::Failed(HarnessError::Disconnected)
            };
        let _ = events.send(RunEvent::Finished(outcome)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_live_connection(
    connection: ConnectionTo<Agent>,
    context: LiveSessionContext,
    initial_key: SessionKey,
    current_key: Arc<Mutex<SessionKey>>,
    handle: LiveSessionHandle,
    first_job: PromptJob,
    first_job_finished: Arc<AtomicBool>,
    active_turn_events: Arc<Mutex<Option<mpsc::Sender<RunEvent>>>>,
    streams: ConnectionStreams,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    mut background_events: Option<mpsc::Sender<RunEvent>>,
    mut background_approvals: Option<mpsc::Receiver<ApprovalResponse>>,
    shutdown: CancellationToken,
) {
    let ConnectionStreams {
        target,
        mut updates,
        mut permissions,
    } = streams;

    let initialize = tokio::select! {
        result = initialize_connection(&connection, context.display_name) => match result {
            Ok(initialize) => initialize,
            Err(error) => {
                finish_job(&first_job.events, &first_job.cancel, Err(error), &first_job_finished, &active_turn_events).await;
                return;
            }
        },
        _ = first_job.cancel.cancelled() => {
            finish_job(&first_job.events, &first_job.cancel, Ok(RunOutcome::Cancelled), &first_job_finished, &active_turn_events).await;
            return;
        }
        _ = shutdown.cancelled() => {
            finish_job(&first_job.events, &first_job.cancel, Ok(RunOutcome::Cancelled), &first_job_finished, &active_turn_events).await;
            return;
        }
        _ = first_job.events.closed() => {
            clear_active_turn(&active_turn_events, Some(&first_job_finished));
            return;
        }
    };

    let cwd = initial_key.cwd.clone();
    let requested_thread_id = first_job.request.thread_id.clone();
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
                finish_job(&first_job.events, &first_job.cancel, Err(error), &first_job_finished, &active_turn_events).await;
                return;
            }
        },
        _ = first_job.cancel.cancelled() => {
            finish_job(&first_job.events, &first_job.cancel, Ok(RunOutcome::Cancelled), &first_job_finished, &active_turn_events).await;
            return;
        }
        _ = shutdown.cancelled() => {
            finish_job(&first_job.events, &first_job.cancel, Ok(RunOutcome::Cancelled), &first_job_finished, &active_turn_events).await;
            return;
        }
        _ = first_job.events.closed() => {
            clear_active_turn(&active_turn_events, Some(&first_job_finished));
            return;
        }
    };

    context
        .pending_first_turn
        .lock()
        .expect("pending_first_turn lock poisoned")
        .remove(&requested_thread_id);

    if session_id.0.as_ref() != requested_thread_id {
        let new_key = SessionKey {
            cwd: cwd.clone(),
            thread_id: session_id.to_string(),
        };
        let old_key = {
            let mut key = current_key.lock().expect("current_key lock poisoned");
            std::mem::replace(&mut *key, new_key.clone())
        };
        context.sessions.rekey(&old_key, new_key, &handle);
        if first_job
            .events
            .send(RunEvent::ThreadIdChanged(session_id.to_string()))
            .await
            .is_err()
        {
            clear_active_turn(&active_turn_events, Some(&first_job_finished));
            close_session_if_supported(&connection, &initialize, session_id).await;
            return;
        }
    }

    target.set_session(session_id.clone());
    target.start_accepting();

    let mut reducer = UpdateReducer::default();
    let mut next_approval_id = 0_u64;
    let mut bg_pending_approvals = HashMap::<String, PendingApproval>::new();

    let mut keep_alive = run_turn_on_session(
        &connection,
        &initialize,
        &context,
        &session_id,
        &mut config_options,
        &mut reducer,
        &mut next_approval_id,
        &mut updates,
        &mut permissions,
        first_job,
        Some(&first_job_finished),
        &active_turn_events,
        &shutdown,
        false,
    )
    .await;

    let mut closed_explicitly = false;
    while keep_alive {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                break;
            }
            command = commands.recv() => {
                match command {
                    Some(SessionCommand::RunPrompt(next_job)) => {
                        keep_alive = run_turn_on_session(
                            &connection,
                            &initialize,
                            &context,
                            &session_id,
                            &mut config_options,
                            &mut reducer,
                            &mut next_approval_id,
                            &mut updates,
                            &mut permissions,
                            *next_job,
                            None,
                            &active_turn_events,
                            &shutdown,
                            true,
                        )
                        .await;
                    }
                    Some(SessionCommand::Subscribe { events, approvals }) => {
                        background_events = Some(events);
                        background_approvals = Some(approvals);
                    }
                    Some(SessionCommand::Close { done }) => {
                        cancel_pending_approvals(&mut bg_pending_approvals, background_events.as_ref()).await;
                        close_session_if_supported(&connection, &initialize, session_id.clone()).await;
                        closed_explicitly = true;
                        let _ = done.send(());
                        break;
                    }
                    None => {
                        break;
                    }
                }
            }
            Some(response) = async {
                match background_approvals.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(pending) = bg_pending_approvals.remove(&response.id) {
                    let reply = permission_response(&pending.options, response.decision);
                    let _ = pending.responder.respond(reply);
                }
            }
            update = updates.recv() => {
                let Some(update) = update else {
                    break;
                };
                let events_to_send = reducer.apply_live(update);
                if let Some(tx) = &background_events {
                    for event in events_to_send {
                        if tx.send(event).await.is_err() {
                            background_events = None;
                            break;
                        }
                    }
                }
            }
            permission = permissions.recv() => {
                let Some((permission, responder)) = permission else {
                    break;
                };
                if let Some(tx) = &background_events {
                    let description = approval_description(
                        &permission,
                        reducer.tool_call(&permission.tool_call.tool_call_id),
                    );
                    next_approval_id += 1;
                    let id = format!("bg-{next_approval_id}");
                    bg_pending_approvals.insert(
                        id.clone(),
                        PendingApproval {
                            responder,
                            options: permission.options,
                        },
                    );
                    if tx
                        .send(RunEvent::ApprovalRequired(ApprovalRequest {
                            id: id.clone(),
                            description,
                        }))
                        .await
                        .is_err()
                    {
                        if let Some(pending) = bg_pending_approvals.remove(&id) {
                            let _ = pending.responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Cancelled,
                            ));
                        }
                        background_events = None;
                    }
                } else {
                    let _ = responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    ));
                }
            }
        }
    }

    cancel_pending_approvals(&mut bg_pending_approvals, background_events.as_ref()).await;
    if !closed_explicitly {
        close_session_if_supported(&connection, &initialize, session_id).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_on_session(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    context: &LiveSessionContext,
    session_id: &SessionId,
    config_options: &mut Vec<SessionConfigOption>,
    reducer: &mut UpdateReducer,
    next_approval_id: &mut u64,
    updates: &mut mpsc::UnboundedReceiver<SessionUpdate>,
    permissions: &mut mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
    mut job: PromptJob,
    first_job_finished: Option<&Arc<AtomicBool>>,
    active_turn_events: &Arc<Mutex<Option<mpsc::Sender<RunEvent>>>>,
    shutdown: &CancellationToken,
    emit_starting: bool,
) -> bool {
    *active_turn_events
        .lock()
        .expect("active turn events lock poisoned") = Some(job.events.clone());

    if emit_starting {
        if job
            .events
            .send(RunEvent::Status(AgentStatus::Starting))
            .await
            .is_err()
        {
            clear_active_turn(active_turn_events, first_job_finished);
            return !shutdown.is_cancelled();
        }
        if job.cancel.is_cancelled() || shutdown.is_cancelled() {
            let _ = job
                .events
                .send(RunEvent::Finished(RunOutcome::Cancelled))
                .await;
            clear_active_turn(active_turn_events, first_job_finished);
            return !shutdown.is_cancelled();
        }
    }

    let prompt_blocks = match build_prompt_blocks(
        job.request.prompt,
        job.request.images,
        initialize.agent_capabilities.prompt_capabilities.image,
        context.display_name,
    ) {
        Ok(blocks) => blocks,
        Err(error) => {
            let outcome = RunOutcome::Failed(error::normalize(error));
            let _ = job.events.send(RunEvent::Finished(outcome)).await;
            clear_active_turn(active_turn_events, first_job_finished);
            return !shutdown.is_cancelled();
        }
    };

    let current_options = std::mem::take(config_options);
    let applied_options = tokio::select! {
        result = async {
            let options = apply_model_settings(connection, session_id, current_options, &job.request.model_settings).await?;
            apply_session_config_overrides(connection, session_id, options, &context.session_configs).await
        } => {
            match result {
                Ok(options) => options,
                Err(error) => {
                    let normalized = error::normalize(error);
                    let keep_alive = !matches!(normalized, HarnessError::Disconnected);
                    let _ = job.events.send(RunEvent::Finished(RunOutcome::Failed(normalized))).await;
                    clear_active_turn(active_turn_events, first_job_finished);
                    return keep_alive && !shutdown.is_cancelled();
                }
            }
        }
        _ = job.cancel.cancelled() => {
            let _ = job.events.send(RunEvent::Finished(RunOutcome::Cancelled)).await;
            clear_active_turn(active_turn_events, first_job_finished);
            return !shutdown.is_cancelled();
        }
        _ = shutdown.cancelled() => {
            let _ = job.events.send(RunEvent::Finished(RunOutcome::Cancelled)).await;
            clear_active_turn(active_turn_events, first_job_finished);
            return false;
        }
        _ = job.events.closed() => {
            clear_active_turn(active_turn_events, first_job_finished);
            return !shutdown.is_cancelled();
        }
    };
    *config_options = applied_options;
    context
        .model_cache
        .lock()
        .expect("model_cache lock poisoned")
        .record_session(
            session_id.0.as_ref(),
            config_options,
            &job.request.model_settings,
        );

    reducer.begin_run(job.run_id);
    if job
        .events
        .send(RunEvent::Status(AgentStatus::Working))
        .await
        .is_err()
    {
        reducer.finish_run();
        clear_active_turn(active_turn_events, first_job_finished);
        return !shutdown.is_cancelled();
    }

    let mut prompt_future = Box::pin(
        connection
            .send_request(PromptRequest::new(session_id.clone(), prompt_blocks))
            .block_task(),
    );

    let mut pending_approvals = HashMap::<String, PendingApproval>::new();
    let mut keep_alive = true;

    let run_result = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                cancel_active_turn(connection, session_id, &mut pending_approvals, &mut prompt_future).await;
                keep_alive = false;
                break Ok(RunOutcome::Cancelled);
            }
            _ = job.cancel.cancelled() => {
                cancel_active_turn(connection, session_id, &mut pending_approvals, &mut prompt_future).await;
                break Ok(RunOutcome::Cancelled);
            }
            _ = job.events.closed() => {
                cancel_active_turn(connection, session_id, &mut pending_approvals, &mut prompt_future).await;
                break Err(anyhow!("Run closed"));
            }
            Some(follow_up) = job.follow_ups.recv() => {
                if job.events.send(RunEvent::FollowUpRejected {
                    id: follow_up.id,
                    error: HarnessError::Other(
                        "ACP does not support follow-up messages while a run is in progress".to_owned(),
                    ),
                }).await.is_err() {
                    cancel_active_turn(connection, session_id, &mut pending_approvals, &mut prompt_future).await;
                    break Err(anyhow!("Run closed"));
                }
            }
            Some(response) = job.approvals.recv() => {
                if let Some(pending) = pending_approvals.remove(&response.id) {
                    let reply = permission_response(&pending.options, response.decision);
                    if let Err(error) = pending.responder.respond(reply) {
                        keep_alive = false;
                        break Err(error.into());
                    }
                }
            }
            update = updates.recv() => {
                let Some(update) = update else {
                    keep_alive = false;
                    break Err(HarnessError::Disconnected.into());
                };
                for event in reducer.apply_live(update) {
                    if job.events.send(event).await.is_err() {
                        cancel_active_turn(connection, session_id, &mut pending_approvals, &mut prompt_future).await;
                        break;
                    }
                }
            }
            permission = permissions.recv() => {
                let Some((permission, responder)) = permission else {
                    keep_alive = false;
                    break Err(HarnessError::Disconnected.into());
                };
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
                if job
                    .events
                    .send(RunEvent::ApprovalRequired(ApprovalRequest { id, description }))
                    .await
                    .is_err()
                {
                    cancel_active_turn(connection, session_id, &mut pending_approvals, &mut prompt_future).await;
                    break Err(anyhow!("Run closed"));
                }
            }
            response = &mut prompt_future => {
                // Flush any updates queued before the prompt response arrived.
                while let Ok(update) = updates.try_recv() {
                    for event in reducer.apply_live(update) {
                        if job.events.send(event).await.is_err() {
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
                        StopReason::Refusal => Err(anyhow!("{} refused to continue", context.display_name)),
                        other => Err(anyhow!("{} stopped unexpectedly ({other:?})", context.display_name)),
                    },
                    Err(error) => Err(error.into()),
                };
            }
        }
    };

    cancel_pending_approvals(&mut pending_approvals, Some(&job.events)).await;
    reducer.finish_run();

    let outcome = match run_result {
        Ok(outcome) => outcome,
        Err(_) if job.cancel.is_cancelled() || shutdown.is_cancelled() => RunOutcome::Cancelled,
        Err(error) => {
            let normalized = error::normalize(error);
            if matches!(normalized, HarnessError::Disconnected) {
                keep_alive = false;
            }
            RunOutcome::Failed(normalized)
        }
    };
    let _ = job.events.send(RunEvent::Finished(outcome)).await;
    clear_active_turn(active_turn_events, first_job_finished);
    keep_alive && !shutdown.is_cancelled()
}

fn clear_active_turn(
    active_turn_events: &Arc<Mutex<Option<mpsc::Sender<RunEvent>>>>,
    first_job_finished: Option<&Arc<AtomicBool>>,
) {
    *active_turn_events
        .lock()
        .expect("active turn events lock poisoned") = None;
    if let Some(flag) = first_job_finished {
        flag.store(true, Ordering::Release);
    }
}

async fn finish_job(
    events: &mpsc::Sender<RunEvent>,
    cancel: &CancellationToken,
    result: Result<RunOutcome>,
    finished: &Arc<AtomicBool>,
    active_turn_events: &Arc<Mutex<Option<mpsc::Sender<RunEvent>>>>,
) {
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(_) if cancel.is_cancelled() => RunOutcome::Cancelled,
        Err(error) => RunOutcome::Failed(error::normalize(error)),
    };
    let _ = events.send(RunEvent::Finished(outcome)).await;
    clear_active_turn(active_turn_events, Some(finished));
}

async fn cancel_pending_approvals(
    pending_approvals: &mut HashMap<String, PendingApproval>,
    events: Option<&mpsc::Sender<RunEvent>>,
) {
    for (id, pending) in pending_approvals.drain() {
        let _ = pending.responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
        if let Some(events) = events {
            let _ = events.send(RunEvent::ApprovalResolved { id }).await;
        }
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
