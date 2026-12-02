use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, ConnectTo, JsonRpcRequest,
    schema::ProtocolVersion,
    v1::{ConnectionTo, Responder, schema::*},
};
use anyhow::{Context, Result, bail};
use t2code_harness::{HarnessError, RunEvent};
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::history::History;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Permission {
    pub request: RequestPermissionRequest,
    responder: Option<Responder<RequestPermissionResponse>>,
}

impl Permission {
    pub fn respond(
        mut self,
        outcome: RequestPermissionOutcome,
    ) -> agent_client_protocol::Result<()> {
        self.responder
            .take()
            .unwrap()
            .respond(RequestPermissionResponse::new(outcome))
    }
}

impl Drop for Permission {
    fn drop(&mut self) {
        if let Some(responder) = self.responder.take() {
            let _ = responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }
    }
}

pub(super) enum Inbound {
    Event(RunEvent),
    Permission(Box<Permission>),
}

#[derive(Default)]
pub(super) struct Session {
    pub history: Mutex<History>,
    loaded: AtomicBool,
    gate: Arc<AsyncMutex<()>>,
    pub receiver: Mutex<Option<mpsc::UnboundedSender<Inbound>>>,
}

impl Session {
    pub fn lock(session: &Arc<Self>) -> Result<OwnedMutexGuard<()>> {
        session
            .gate
            .clone()
            .try_lock_owned()
            .map_err(|_| HarnessError::ThreadBusy.into())
    }

    pub fn set_loaded(&self, loaded: bool) {
        self.loaded.store(loaded, Ordering::Release);
    }
}

pub(super) struct Connection {
    pub client: ConnectionTo<Agent>,
    pub capabilities: AgentCapabilities,
    pub initialized: InitializeResponse,
    sessions: Arc<Mutex<HashMap<String, Arc<Session>>>>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Connection {
    pub async fn open(command: &[String]) -> Result<Self> {
        let (program, args) = command
            .split_first()
            .context("ACP agent command is empty")?;
        let agent = AcpAgent::new(AcpAgentConfig::new(program).args(args.iter().cloned()));
        Self::open_transport(agent).await
    }

    pub async fn open_transport(agent: impl ConnectTo<Client>) -> Result<Self> {
        let sessions = Arc::new(Mutex::new(HashMap::<String, Arc<Session>>::new()));
        let notification_sessions = sessions.clone();
        let permission_sessions = sessions.clone();
        let stop = CancellationToken::new();
        let task_stop = stop.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            let (initialized_tx, initialized_rx) = oneshot::channel();
            let result = Client
                .v1()
                .name("t2code")
                .on_receive_notification(
                    async move |notification: SessionNotification, _connection| {
                        let session = notification_sessions
                            .lock()
                            .unwrap()
                            .get(&notification.session_id.to_string())
                            .cloned();
                        if let Some(session) = session {
                            let sender = session.receiver.lock().unwrap().clone();
                            let live = sender.is_some();
                            let events = session
                                .history
                                .lock()
                                .unwrap()
                                .apply(notification.update, live);
                            if let Some(sender) = sender {
                                for event in events {
                                    let _ = sender.send(Inbound::Event(event));
                                }
                            }
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest,
                                responder: Responder<RequestPermissionResponse>,
                                _connection| {
                        let session = permission_sessions
                            .lock()
                            .unwrap()
                            .get(&request.session_id.to_string())
                            .cloned();
                        let sender =
                            session.and_then(|session| session.receiver.lock().unwrap().clone());
                        if let Some(sender) = sender {
                            if let Err(error) =
                                sender.send(Inbound::Permission(Box::new(Permission {
                                    request,
                                    responder: Some(responder),
                                })))
                                && let Inbound::Permission(permission) = error.0
                            {
                                permission.respond(RequestPermissionOutcome::Cancelled)?;
                            }
                        } else {
                            responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Cancelled,
                            ))?;
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(agent, async move |client| {
                    let initialized = request(
                        &client,
                        InitializeRequest::new(ProtocolVersion::V1)
                            .client_info(Implementation::new("t2code", env!("CARGO_PKG_VERSION"))),
                    )
                    .await;
                    match initialized {
                        Ok(initialized) if initialized.protocol_version == ProtocolVersion::V1 => {
                            let _ = initialized_tx.send(Ok((client.clone(), initialized)));
                            tokio::select! {
                                _ = task_stop.cancelled() => {},
                                _ = client.incoming_closed() => {},
                            }
                            Ok(())
                        }
                        Ok(_) => {
                            let _ = initialized_tx.send(Err(anyhow::anyhow!(
                                "ACP agent did not negotiate protocol version 1"
                            )));
                            Ok(())
                        }
                        Err(error) => {
                            let _ = initialized_tx.send(Err(error));
                            Ok(())
                        }
                    }
                });
            tokio::pin!(result);
            tokio::select! {
                result = &mut result => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("ACP startup failed: {result:?}")));
                }
                initialized = initialized_rx => {
                    let _ = ready_tx.send(initialized.unwrap_or_else(|_| Err(anyhow::anyhow!("ACP agent disconnected during initialization"))));
                    let _ = result.await;
                }
            }
        }));
        match tokio::time::timeout(REQUEST_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok((client, initialized)))) => Ok(Self {
                client,
                capabilities: initialized.agent_capabilities.clone(),
                initialized,
                sessions,
                stop,
                task: task.detach(),
            }),
            outcome => {
                task.abort();
                match outcome {
                    Ok(Ok(Err(error))) => Err(error),
                    Err(_) => Err(HarnessError::Timeout.into()),
                    _ => Err(HarnessError::Disconnected.into()),
                }
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.task.is_finished() || self.stop.is_cancelled()
    }

    pub fn disconnect(&self) {
        self.stop.cancel();
    }

    pub fn session(&self, id: &str) -> Arc<Session> {
        self.sessions
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    pub async fn load_session(&self, session: &Session, cwd: &Path, id: &str) -> Result<()> {
        if session.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        if !self.capabilities.load_session {
            bail!("ACP agent does not support session/load");
        }
        let cwd = std::fs::canonicalize(cwd)?;
        session.history.lock().unwrap().clear();
        request(&self.client, LoadSessionRequest::new(id.to_owned(), cwd)).await?;
        session.set_loaded(true);
        Ok(())
    }

    pub async fn close_session(&self, id: &str) -> Result<()> {
        let session = self.sessions.lock().unwrap().get(id).cloned();
        if let Some(session) = session {
            let _guard = Session::lock(&session)?;
            if session.loaded.load(Ordering::Acquire) {
                if self.capabilities.session_capabilities.close.is_none() {
                    bail!("ACP agent cannot close the active session before deletion");
                }
                request(&self.client, CloseSessionRequest::new(id.to_owned())).await?;
            }
            self.sessions.lock().unwrap().remove(id);
        }
        Ok(())
    }
}

pub(super) async fn request<R: JsonRpcRequest>(
    client: &ConnectionTo<Agent>,
    params: R,
) -> Result<R::Response> {
    let method = params.method().to_owned();
    tokio::time::timeout(REQUEST_TIMEOUT, client.send_request(params).block_task())
        .await
        .with_context(|| format!("ACP {method} timed out"))?
        .with_context(|| format!("ACP {method} failed"))
}

pub(super) fn model_configuration(options: Option<&[SessionConfigOption]>) -> (String, String) {
    let mut model = "unknown".to_owned();
    let mut effort = "default".to_owned();
    for option in options.unwrap_or_default() {
        if let SessionConfigKind::Select(select) = &option.kind {
            let value = select.current_value.to_string();
            match option.id.0.as_ref() {
                "model" => model = value,
                "reasoning_effort" | "thought_level" => effort = value,
                _ => {}
            }
        }
    }
    (model, effort)
}
