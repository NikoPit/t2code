use std::{
    collections::{HashMap, HashSet},
    path::Path,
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
            CancelNotification, CompleteElicitationNotification, ContentBlock,
            CreateElicitationRequest, CreateElicitationResponse,
            ElicitationAction as AcpElicitationAction, ElicitationMode as AcpElicitationMode,
            ElicitationScope, ImageContent, InitializeResponse, LoadSessionRequest,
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
    AgentStatus, ApprovalRequest, ApprovalResponse, ElicitationResponse, FollowUpRequest,
    HarnessError, PromptImage, RunEvent, RunOutcome, RunRequest,
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelMetadataCache,
    activity::{approval_description, permission_response},
    connection::{
        REQUEST_TIMEOUT, SHUTDOWN_TIMEOUT, close_session_if_supported, initialize_connection,
        resolve_cwd, send_request, send_request_raw,
    },
    elicitation::{from_acp_request, to_acp_response},
    error::{is_fatal_session_error, is_not_found},
    models::{apply_model_settings, apply_session_config_overrides},
    transcript::UpdateReducer,
};

pub(crate) struct RunContext {
    pub(crate) display_name: &'static str,
    pub(crate) run_id: u64,
    pub(crate) session_configs: Vec<(String, String)>,
    pub(crate) pending_first_turn: Arc<Mutex<HashSet<String>>>,
    pub(crate) model_cache: Arc<Mutex<ModelMetadataCache>>,
}

struct RunChannels<'a> {
    events: &'a mpsc::Sender<RunEvent>,
    approvals: mpsc::Receiver<ApprovalResponse>,
    elicitations: mpsc::Receiver<ElicitationResponse>,
    follow_ups: mpsc::Receiver<FollowUpRequest>,
    cancel: &'a CancellationToken,
}

struct ConnectionStreams {
    target: Arc<SessionTarget>,
    updates: mpsc::UnboundedReceiver<SessionUpdate>,
    permissions: mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
    elicitations: mpsc::UnboundedReceiver<(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    )>,
    elicitation_completions: mpsc::UnboundedReceiver<CompleteElicitationNotification>,
}

struct PendingApproval {
    responder: Responder<RequestPermissionResponse>,
    options: Vec<PermissionOption>,
}

struct PendingElicitation {
    responder: Responder<CreateElicitationResponse>,
    is_url_mode: bool,
    url_elicitation_id: Option<String>,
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
    fn matches_scope(&self, scope: &ElicitationScope) -> bool {
        match scope {
            ElicitationScope::Session(session) => self.matches(&session.session_id),
            ElicitationScope::Request(_) => self.accepting_updates.load(Ordering::Acquire),
            _ => false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_prompt(
    transport: DynConnectTo<Client>,
    context: RunContext,
    request: RunRequest,
    events: &mpsc::Sender<RunEvent>,
    approvals: mpsc::Receiver<ApprovalResponse>,
    elicitations: mpsc::Receiver<ElicitationResponse>,
    follow_ups: mpsc::Receiver<FollowUpRequest>,
    cancel: &CancellationToken,
) -> Result<RunOutcome> {
    events.send(RunEvent::Status(AgentStatus::Starting)).await?;
    if cancel.is_cancelled() {
        return Ok(RunOutcome::Cancelled);
    }

    let (update_tx, update_rx) = mpsc::unbounded_channel::<SessionUpdate>();
    let (permission_tx, permission_rx) = mpsc::unbounded_channel::<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>();
    let (elicitation_tx, elicitation_rx) = mpsc::unbounded_channel::<(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    )>();
    let (elicitation_complete_tx, elicitation_complete_rx) =
        mpsc::unbounded_channel::<CompleteElicitationNotification>();
    let target = Arc::new(SessionTarget::new());

    let notification_target = Arc::clone(&target);
    let notification_tx = update_tx.clone();
    let permission_target = Arc::clone(&target);
    let elicitation_target = Arc::clone(&target);

    let outcome = Arc::new(Mutex::new(None::<Result<RunOutcome>>));
    let outcome_slot = Arc::clone(&outcome);
    let events_clone = events.clone();
    let cancel_clone = cancel.clone();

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
            async move |notification: CompleteElicitationNotification, _cx| {
                let _ = elicitation_complete_tx.send(notification);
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
        .on_receive_request(
            async move |request: CreateElicitationRequest,
                        responder: Responder<CreateElicitationResponse>,
                        _cx| {
                if elicitation_target.matches_scope(request.scope()) {
                    if elicitation_tx.send((request, responder)).is_err() {
                        return Ok(());
                    }
                    Ok(())
                } else {
                    responder.respond(CreateElicitationResponse::new(AcpElicitationAction::Cancel))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |connection| {
            let result = drive_connection(
                connection,
                context,
                request,
                ConnectionStreams {
                    target,
                    updates: update_rx,
                    permissions: permission_rx,
                    elicitations: elicitation_rx,
                    elicitation_completions: elicitation_complete_rx,
                },
                RunChannels {
                    events: &events_clone,
                    approvals,
                    elicitations,
                    follow_ups,
                    cancel: &cancel_clone,
                },
            )
            .await;
            *outcome_slot.lock().expect("outcome lock poisoned") = Some(result);
            Ok(())
        })
        .await;

    if let Some(result) = outcome.lock().expect("outcome lock poisoned").take() {
        return result;
    }
    connection_result.map_err(anyhow::Error::from)?;
    Ok(RunOutcome::Succeeded)
}

async fn drive_connection(
    connection: ConnectionTo<Agent>,
    context: RunContext,
    request: RunRequest,
    streams: ConnectionStreams,
    channels: RunChannels<'_>,
) -> Result<RunOutcome> {
    let RunContext {
        display_name,
        run_id,
        session_configs,
        pending_first_turn,
        model_cache,
    } = context;
    let ConnectionStreams {
        target,
        mut updates,
        mut permissions,
        mut elicitations,
        mut elicitation_completions,
    } = streams;
    let RunChannels {
        events,
        mut approvals,
        elicitations: mut elicitation_responses,
        mut follow_ups,
        cancel,
    } = channels;
    let initialize = tokio::select! {
        result = initialize_connection(&connection, display_name) => result?,
        _ = cancel.cancelled() => return Ok(RunOutcome::Cancelled),
        _ = events.closed() => bail!("Run closed"),
    };

    let cwd = resolve_cwd(&request.working_dir)?;
    let requested_thread_id = request.thread_id.clone();
    let is_turnless = pending_first_turn
        .lock()
        .expect("pending_first_turn lock poisoned")
        .contains(&requested_thread_id);

    let (session_id, config_options) = tokio::select! {
        result = open_session(
            &connection,
            &initialize,
            &cwd,
            &requested_thread_id,
            is_turnless,
            display_name,
        ) => result?,
        _ = cancel.cancelled() => return Ok(RunOutcome::Cancelled),
        _ = events.closed() => bail!("Run closed"),
    };

    pending_first_turn
        .lock()
        .expect("pending_first_turn lock poisoned")
        .remove(&requested_thread_id);

    if session_id.0.as_ref() != requested_thread_id {
        events
            .send(RunEvent::ThreadIdChanged(session_id.to_string()))
            .await?;
    }

    let prompt_blocks = build_prompt_blocks(
        request.prompt,
        request.images,
        initialize.agent_capabilities.prompt_capabilities.image,
        display_name,
    )?;

    let applied_options = tokio::select! {
        result = async {
            let options = apply_model_settings(&connection, &session_id, config_options, &request.model_settings).await?;
            apply_session_config_overrides(&connection, &session_id, options, &session_configs).await
        } => {
            result?
        }
        _ = cancel.cancelled() => {
            close_session_if_supported(&connection, &initialize, session_id).await;
            return Ok(RunOutcome::Cancelled);
        }
        _ = events.closed() => {
            close_session_if_supported(&connection, &initialize, session_id).await;
            bail!("Run closed");
        }
    };
    model_cache
        .lock()
        .expect("model_cache lock poisoned")
        .record_session(
            session_id.0.as_ref(),
            &applied_options,
            &request.model_settings,
        );

    target.set_session(session_id.clone());
    target.start_accepting();
    events.send(RunEvent::Status(AgentStatus::Working)).await?;

    let mut prompt_future = Box::pin(
        connection
            .send_request(PromptRequest::new(session_id.clone(), prompt_blocks))
            .block_task(),
    );

    let mut reducer = UpdateReducer::for_live_run(run_id);
    let mut pending_approvals = HashMap::<String, PendingApproval>::new();
    let mut pending_elicitations = HashMap::<String, PendingElicitation>::new();
    let mut next_approval_id = 0_u64;
    let mut next_elicitation_id = 0_u64;

    let run_result = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancel_active_turn(
                    &connection,
                    &session_id,
                    &mut pending_approvals,
                    &mut pending_elicitations,
                    &mut prompt_future,
                )
                .await;
                break Ok(RunOutcome::Cancelled);
            }
            _ = events.closed() => {
                cancel_active_turn(
                    &connection,
                    &session_id,
                    &mut pending_approvals,
                    &mut pending_elicitations,
                    &mut prompt_future,
                )
                .await;
                break Err(anyhow!("Run closed"));
            }
            Some(follow_up) = follow_ups.recv() => {
                events.send(RunEvent::FollowUpRejected {
                    id: follow_up.id,
                    error: HarnessError::Other(
                        "ACP does not support follow-up messages while a run is in progress".to_owned(),
                    ),
                }).await?;
            }
            Some(response) = approvals.recv() => {
                if let Some(pending) = pending_approvals.remove(&response.id) {
                    let reply = permission_response(&pending.options, response.decision);
                    pending.responder.respond(reply)?;
                }
            }
            Some(response) = elicitation_responses.recv() => {
                if let Some(pending) = pending_elicitations.remove(&response.id) {
                    let reply = to_acp_response(response.action, pending.is_url_mode);
                    pending.responder.respond(reply)?;
                }
            }
            Some(completion) = elicitation_completions.recv() => {
                let completed_id = completion.elicitation_id.to_string();
                let matching_id = pending_elicitations
                    .iter()
                    .find(|(_, pending)| {
                        pending.url_elicitation_id.as_deref() == Some(completed_id.as_str())
                    })
                    .map(|(id, _)| id.clone());
                if let Some(id) = matching_id
                    && let Some(pending) = pending_elicitations.remove(&id)
                {
                    let reply = to_acp_response(
                        t2code_harness::ElicitationAction::Accept(Default::default()),
                        true,
                    );
                    let _ = pending.responder.respond(reply);
                    events.send(RunEvent::ElicitationResolved { id }).await?;
                }
            }
            Some(update) = updates.recv() => {
                for event in reducer.apply_live(update) {
                    events.send(event).await?;
                }
            }
            Some((permission, responder)) = permissions.recv() => {
                let description = approval_description(
                    &permission,
                    reducer.tool_call(&permission.tool_call.tool_call_id),
                );
                next_approval_id += 1;
                let id = next_approval_id.to_string();
                pending_approvals.insert(
                    id.clone(),
                    PendingApproval {
                        responder,
                        options: permission.options,
                    },
                );
                events
                    .send(RunEvent::ApprovalRequired(ApprovalRequest { id, description }))
                    .await?;
            }
            Some((elicitation, responder)) = elicitations.recv() => {
                next_elicitation_id += 1;
                let id = next_elicitation_id.to_string();
                let (is_url_mode, url_elicitation_id) = match &elicitation.mode {
                    AcpElicitationMode::Url(url) => (true, Some(url.elicitation_id.to_string())),
                    _ => (false, None),
                };
                match from_acp_request(id.clone(), &elicitation) {
                    Some(request) => {
                        pending_elicitations.insert(
                            id,
                            PendingElicitation {
                                responder,
                                is_url_mode,
                                url_elicitation_id,
                            },
                        );
                        events
                            .send(RunEvent::ElicitationRequired(request))
                            .await?;
                    }
                    None => {
                        let _ = responder
                            .respond(CreateElicitationResponse::new(AcpElicitationAction::Decline));
                    }
                }
            }
            response = &mut prompt_future => {
                // Flush any updates queued before the prompt response arrived.
                while let Ok(update) = updates.try_recv() {
                    for event in reducer.apply_live(update) {
                        events.send(event).await?;
                    }
                }
                break match response {
                    Ok(response) => match response.stop_reason {
                        StopReason::EndTurn
                        | StopReason::MaxTokens
                        | StopReason::MaxTurnRequests => Ok(RunOutcome::Succeeded),
                        StopReason::Cancelled => Ok(RunOutcome::Cancelled),
                        StopReason::Refusal => Err(anyhow!("{display_name} refused to continue")),
                        other => Err(anyhow!("{display_name} stopped unexpectedly ({other:?})")),
                    },
                    Err(error) => Err(error.into()),
                };
            }
        }
    };

    for (id, pending) in pending_approvals.drain() {
        let _ = pending.responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
        let _ = events.send(RunEvent::ApprovalResolved { id }).await;
    }
    for (id, pending) in pending_elicitations.drain() {
        let _ = pending
            .responder
            .respond(CreateElicitationResponse::new(AcpElicitationAction::Cancel));
        let _ = events.send(RunEvent::ElicitationResolved { id }).await;
    }

    close_session_if_supported(&connection, &initialize, session_id).await;
    run_result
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
    pending_elicitations: &mut HashMap<String, PendingElicitation>,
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
    for (_, pending) in pending_elicitations.drain() {
        let _ = pending
            .responder
            .respond(CreateElicitationResponse::new(AcpElicitationAction::Cancel));
    }
    let _ = timeout(SHUTDOWN_TIMEOUT, prompt_future).await;
}
