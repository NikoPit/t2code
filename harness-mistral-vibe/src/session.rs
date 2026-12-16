//! The long-lived half of the harness: one app-server child per opened thread.
//!
//! The child is spawned when the session opens, attaches to the thread, and is torn down when
//! the [`SessionHandle`] drops. A turn is driven by the notifications the server pushes for the
//! thread: history entries become transcript items, stats become context usage, and callbacks
//! become approvals or questions.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use t2code_harness::{
    AgentStatus, ApprovalResponse, ContextCost, ContextUsage, ElicitationAction,
    ElicitationResponse, FollowUpDelivery, FollowUpRequest, HarnessError, ModelSettings,
    PromptInput, RunEvent, RunOutcome, SessionCommand, SessionHandle, ThreadMessage,
    TranscriptMessageId,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    patch,
    protocol::{
        self, AttachResponse, CallbackEntry, Session, SessionState, Stats, Turn, UserInputDetail,
    },
    rpc::{Connection, Inbound, RequestId, RpcError},
    translate,
};

/// How long a closing session waits for the app server to save before the child is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Everything one session needs to start its app-server child.
pub(crate) struct SessionConfig {
    pub(crate) command: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: PathBuf,
    /// Thread to attach to; empty opens a new one.
    pub(crate) thread_id: String,
}

/// Turns any failure into the harness error the app renders.
pub(crate) fn normalize(error: anyhow::Error) -> HarnessError {
    if let Some(error) = error.downcast_ref::<HarnessError>() {
        return error.clone();
    }
    if let Some(error) = error.downcast_ref::<RpcError>()
        && error.code == "closed"
    {
        return HarnessError::Disconnected;
    }
    HarnessError::Other(format!("{error:#}"))
}

/// Opens the session and returns the handle the app drives it with.
pub(crate) fn spawn(config: SessionConfig, display_name: &'static str) -> SessionHandle {
    let (events, event_rx) = mpsc::channel(128);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();

    tokio::spawn(async move {
        let spawned = Connection::spawn_with_inbound(&config.command, &config.args, &config.cwd);
        match spawned {
            Ok((connection, inbound)) => {
                open_session(
                    connection,
                    inbound,
                    config.cwd,
                    config.thread_id,
                    display_name,
                    events,
                    command_rx,
                    task_shutdown,
                )
                .await;
            }
            Err(error) => {
                fail_commands(command_rx, &error).await;
                let _ = events
                    .send(RunEvent::Finished(RunOutcome::Failed(normalize(error))))
                    .await;
            }
        }
    });

    SessionHandle::new(event_rx, commands, shutdown)
}

/// Opens a session over already-connected streams, which is how tests drive a fake server.
#[cfg(test)]
pub(crate) fn spawn_over<R, W>(
    reader: R,
    writer: W,
    cwd: PathBuf,
    thread_id: &str,
    display_name: &'static str,
) -> SessionHandle
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (events, event_rx) = mpsc::channel(128);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let thread_id = thread_id.to_owned();
    let (connection, inbound) = Connection::from_io(reader, writer);

    tokio::spawn(async move {
        open_session(
            connection,
            inbound,
            cwd,
            thread_id,
            display_name,
            events,
            command_rx,
            task_shutdown,
        )
        .await;
    });

    SessionHandle::new(event_rx, commands, shutdown)
}

/// What the attach answered with: the typed state, and the raw session it patched from.
struct Opening {
    response: AttachResponse,
    session: Value,
}

#[allow(clippy::too_many_arguments)]
async fn open_session(
    connection: Connection,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    cwd: PathBuf,
    thread_id: String,
    display_name: &'static str,
    events: mpsc::Sender<RunEvent>,
    commands: mpsc::UnboundedReceiver<SessionCommand>,
    shutdown: CancellationToken,
) {
    let opening = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return,
        result = async {
            connection.initialize(&cwd).await?;
            attach(&connection, &cwd, &thread_id).await
        } => result,
    };
    match opening {
        Ok(opening) => {
            let mut session = SessionTask::new(connection, events, display_name, &thread_id);
            session.install(opening).await;
            session.drive(inbound, commands, &shutdown).await;
        }
        Err(error) => {
            fail_commands(commands, &error).await;
            let _ = events
                .send(RunEvent::Finished(RunOutcome::Failed(normalize(error))))
                .await;
        }
    }
}

/// Resumes the thread the app asks for, or starts it when the app server does not hold it yet.
async fn attach(connection: &Connection, cwd: &Path, thread_id: &str) -> Result<Opening> {
    let cwd = cwd.to_string_lossy();
    if thread_id.is_empty() {
        return start_session(connection, &cwd, None).await;
    }

    let resume = json!({
        "sessionId": thread_id,
        "agentConfig": { "cwd": cwd },
    });
    match connection.request("session/resume", resume).await {
        Ok(value) => read_opening(value).context("could not read the resumed session"),
        Err(error) if RpcError::is_not_found(&error) => {
            start_session(connection, &cwd, Some(thread_id)).await
        }
        Err(error) => Err(error).with_context(|| format!("could not resume session {thread_id}")),
    }
}

async fn start_session(
    connection: &Connection,
    cwd: &str,
    session_id: Option<&str>,
) -> Result<Opening> {
    let mut params = json!({ "agentConfig": { "cwd": cwd } });
    if let Some(session_id) = session_id {
        params["sessionId"] = json!(session_id);
    }
    let value = connection.request("session/start", params).await?;
    read_opening(value).context("could not read the started session")
}

fn read_opening(value: Value) -> Result<Opening> {
    let session = value
        .get("state")
        .and_then(|state| state.get("session"))
        .cloned()
        .context("the app server answered without a session")?;
    let response: AttachResponse = serde_json::from_value(value)?;
    Ok(Opening { response, session })
}

/// Answers the prompts and forks the app queued while the session was opening.
async fn fail_commands(
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    error: &anyhow::Error,
) {
    let message = format!("{error:#}");
    commands.close();
    while let Ok(command) = commands.try_recv() {
        match command {
            SessionCommand::Prompt { ack, .. } => {
                let _ = ack.send(Err(anyhow::anyhow!("{message}")));
            }
            SessionCommand::Fork { ack } => {
                let _ = ack.send(Err(anyhow::anyhow!("{message}")));
            }
            _ => {}
        }
    }
}

enum Flow {
    Continue,
    Close(Option<oneshot::Sender<()>>),
}

struct SessionTask {
    connection: Connection,
    events: mpsc::Sender<RunEvent>,
    display_name: &'static str,
    session_id: String,
    /// Last known `PublicSession`, patched as the server updates it.
    session: Value,
    /// Every history entry seen so far, so patches apply to the right shape.
    entries: HashMap<String, Value>,
    /// Item IDs each entry rendered as, so activities it no longer has can be removed.
    rendered: HashMap<String, Vec<TranscriptMessageId>>,
    /// Callbacks the user has not answered yet, by callback ID.
    pending: HashMap<String, CallbackEntry>,
    active_turn: Option<String>,
    /// Whether this session started the running turn, so only its own turns report an outcome.
    owns_turn: bool,
    context_window: Option<u64>,
    stats: Option<Stats>,
    /// Thread the app asked to open, so an attach under another ID is reported.
    requested_thread_id: String,
}

impl SessionTask {
    fn new(
        connection: Connection,
        events: mpsc::Sender<RunEvent>,
        display_name: &'static str,
        requested_thread_id: &str,
    ) -> Self {
        Self {
            connection,
            events,
            display_name,
            session_id: String::new(),
            session: Value::Null,
            entries: HashMap::new(),
            rendered: HashMap::new(),
            pending: HashMap::new(),
            active_turn: None,
            owns_turn: false,
            context_window: None,
            stats: None,
            requested_thread_id: requested_thread_id.to_owned(),
        }
    }

    /// Reports what the attach found: a renamed thread ID, its title, and any usage it knows.
    async fn install(&mut self, opening: Opening) {
        let state = opening.response.state;
        self.session_id = state.session.id.clone();
        self.session = opening.session;
        self.active_turn = state.session.status.active_turn_id.clone();

        if !self.requested_thread_id.is_empty() && self.requested_thread_id != self.session_id {
            self.emit(RunEvent::ThreadIdChanged(self.session_id.clone()))
                .await;
        }
        if let Some(title) = state.session.name() {
            self.emit(RunEvent::ThreadTitleChanged(Some(title))).await;
        }
        self.emit_usage().await;
    }

    async fn emit(&self, event: RunEvent) -> bool {
        self.events.send(event).await.is_ok()
    }

    async fn drive(
        &mut self,
        mut inbound: mpsc::UnboundedReceiver<Inbound>,
        mut commands: mpsc::UnboundedReceiver<SessionCommand>,
        shutdown: &CancellationToken,
    ) {
        let mut close_done = None;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = self.events.closed() => break,
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    match self.handle_command(command).await {
                        Flow::Continue => {}
                        Flow::Close(done) => {
                            close_done = done;
                            break;
                        }
                    }
                }
                message = inbound.recv() => match message {
                    Some(Inbound::Notification { method, params }) => {
                        self.handle_notification(&method, params).await;
                    }
                    Some(Inbound::Request { id, method, params }) => {
                        self.handle_request(id, &method, params).await;
                    }
                    Some(Inbound::Closed) | None => {
                        self.finish_turn(RunOutcome::Failed(HarnessError::Disconnected))
                            .await;
                        break;
                    }
                },
            }
        }

        // A session closing mid-turn ends that turn: the app must stop waiting on it.
        if self.owns_turn {
            self.finish_turn(RunOutcome::Cancelled).await;
        }
        self.cancel_pending().await;
        let _ = timeout(
            STOP_TIMEOUT,
            self.connection.request(
                "session/stop",
                json!({ "sessionId": self.session_id, "reason": "t2code closed the session" }),
            ),
        )
        .await;
        if let Some(done) = close_done {
            let _ = done.send(());
        }
    }

    async fn handle_command(&mut self, command: SessionCommand) -> Flow {
        match command {
            SessionCommand::Prompt { input, ack } => {
                let _ = ack.send(Ok(()));
                self.start_turn(input).await;
            }
            SessionCommand::FollowUp(request) => self.follow_up(request).await,
            SessionCommand::Approval(response) => self.answer_approval(response).await,
            SessionCommand::Elicitation(response) => self.answer_elicitation(response).await,
            SessionCommand::CancelTurn => self.cancel_turn().await,
            SessionCommand::Fork { ack } => {
                let _ = ack.send(self.fork().await);
            }
            SessionCommand::Close { done } => return Flow::Close(Some(done)),
        }
        Flow::Continue
    }

    async fn start_turn(&mut self, input: PromptInput) {
        self.active_turn = None;
        self.owns_turn = false;
        self.emit(RunEvent::Status(AgentStatus::Starting)).await;

        if let Err(error) = self.apply_model_settings(&input.model_settings).await {
            self.emit(RunEvent::Finished(RunOutcome::Failed(normalize(error))))
                .await;
            return;
        }

        let params = json!({
            "sessionId": self.session_id,
            "message": translate::content_blocks(&input.prompt, &input.images),
        });
        match self.connection.request("turn/start", params).await {
            Ok(value) => {
                let turn: Turn = serde_json::from_value(value["turn"].clone()).unwrap_or_default();
                if turn.id.is_empty() {
                    self.emit(RunEvent::Finished(RunOutcome::Failed(HarnessError::Other(
                        format!("{} did not start a turn", self.display_name),
                    ))))
                    .await;
                    return;
                }
                self.active_turn = Some(turn.id);
                self.owns_turn = true;
                self.emit(RunEvent::Status(AgentStatus::Working)).await;
            }
            Err(error) => {
                self.emit(RunEvent::Finished(RunOutcome::Failed(normalize(error))))
                    .await;
            }
        }
    }

    /// Applies the model and effort a prompt asks for, when the session is not running them.
    async fn apply_model_settings(&mut self, settings: &ModelSettings) -> Result<()> {
        let current: Session = serde_json::from_value(self.session.clone()).unwrap_or_default();
        let current_model = current.model;
        let current_effort = current.reasoning_effort;
        let model = settings
            .model
            .clone()
            .filter(|model| !model.trim().is_empty())
            .filter(|model| Some(model) != current_model.as_ref());
        let effort = settings
            .reasoning_effort
            .clone()
            .filter(|effort| !effort.trim().is_empty())
            .filter(|effort| Some(effort) != current_effort.as_ref());
        if model.is_none() && effort.is_none() {
            return Ok(());
        }

        let mut params = json!({ "sessionId": self.session_id, "sessionOnly": true });
        if let Some(model) = &model {
            params["modelAlias"] = json!(model);
        }
        if let Some(effort) = &effort {
            params["reasoningEffort"] = json!(effort);
        }
        self.connection
            .request("config/model/write", params)
            .await?;
        if let Some(model) = model {
            self.session["model"] = json!(model);
        }
        if let Some(effort) = effort {
            self.session["reasoningEffort"] = json!(effort);
        }
        Ok(())
    }

    async fn follow_up(&mut self, request: FollowUpRequest) {
        let FollowUpRequest {
            id,
            text,
            images,
            delivery,
        } = request;
        let message = translate::content_blocks(&text, &images);
        let result = match delivery {
            FollowUpDelivery::Steer => self.steer(message).await,
            FollowUpDelivery::Queue => self.enqueue(message).await,
        };
        match result {
            Ok(()) => {
                self.emit(RunEvent::FollowUpAccepted { id, text, delivery })
                    .await;
            }
            Err(error) => {
                self.emit(RunEvent::FollowUpRejected {
                    id,
                    error: normalize(error),
                })
                .await;
            }
        }
    }

    /// Injects a message into the running turn.
    async fn steer(&mut self, message: Value) -> Result<()> {
        let Some(turn) = self.active_turn.clone() else {
            bail!("no run is currently in progress");
        };
        self.connection
            .request(
                "turn/steer",
                json!({
                    "sessionId": self.session_id,
                    "expectedTurnId": turn,
                    "message": message,
                }),
            )
            .await?;
        Ok(())
    }

    /// Queues a message for the app server to run once the current turn is over.
    async fn enqueue(&mut self, message: Value) -> Result<()> {
        self.connection
            .request(
                "session/turn/enqueue",
                json!({
                    "sessionId": self.session_id,
                    "entries": [{ "role": "user", "content": message }],
                }),
            )
            .await?;
        Ok(())
    }

    async fn cancel_turn(&mut self) {
        self.cancel_pending().await;
        if let Some(turn) = self.active_turn.clone() {
            let _ = self
                .connection
                .request(
                    "turn/interrupt",
                    json!({ "sessionId": self.session_id, "expectedTurnId": turn }),
                )
                .await;
        }
        self.finish_turn(RunOutcome::Cancelled).await;
    }

    async fn answer_approval(&mut self, response: ApprovalResponse) {
        let Some(callback) = self.pending.remove(&response.id) else {
            return;
        };
        let output = translate::approval_output(response.decision);
        self.send_callback_result(&callback.callback_id, output)
            .await;
        let _ = self
            .emit(RunEvent::ApprovalResolved { id: response.id })
            .await;
    }

    async fn answer_elicitation(&mut self, response: ElicitationResponse) {
        let Some(callback) = self.pending.remove(&response.id) else {
            return;
        };
        let Ok(detail) = serde_json::from_value::<UserInputDetail>(callback.detail.clone()) else {
            return;
        };
        let output = translate::user_input_output(&detail.request, &response.action);
        self.send_callback_result(&callback.callback_id, output)
            .await;
        let _ = self
            .emit(RunEvent::ElicitationResolved { id: response.id })
            .await;
        if let ElicitationAction::Accept(_) = response.action {
            // The agent's next model call answers the question; nothing else to do here.
        }
    }

    async fn send_callback_result(&mut self, callback_id: &str, output: Value) {
        let params = json!({
            "sessionId": self.session_id,
            "result": { "callbackId": callback_id, "output": output },
        });
        if let Err(error) = self.connection.request("callback/result", params).await {
            self.emit(RunEvent::Diagnostic(format!(
                "could not answer {}: {error}",
                self.display_name
            )))
            .await;
        }
    }

    async fn fork(&mut self) -> Result<String> {
        let value = self
            .connection
            .request(
                "session/fork",
                json!({ "sourceSessionId": self.session_id, "attach": false }),
            )
            .await?;
        let id = value["state"]["session"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            bail!("{} did not report the forked session", self.display_name);
        }
        Ok(id)
    }

    /// Resolves the callbacks still open, so the app does not wait on an answer that is gone.
    async fn cancel_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for (id, callback) in pending {
            match callback.kind() {
                "user_input" => {
                    self.send_callback_result(
                        &callback.callback_id,
                        json!({
                            "type": "user_input",
                            "result": { "answers": [], "cancelled": true },
                        }),
                    )
                    .await;
                    let _ = self.emit(RunEvent::ElicitationResolved { id }).await;
                }
                "approval" => {
                    // `cancel_turn` is the app server's own answer for an approval whose turn
                    // is ending.
                    self.send_callback_result(
                        &callback.callback_id,
                        json!({ "type": "approval", "decision": { "type": "cancel_turn" } }),
                    )
                    .await;
                    let _ = self.emit(RunEvent::ApprovalResolved { id }).await;
                }
                _ => {
                    let _ = self.emit(RunEvent::ApprovalResolved { id }).await;
                }
            }
        }
    }

    async fn handle_request(&mut self, id: RequestId, method: &str, params: Value) {
        if method != "callback/call" {
            self.connection.respond_error(
                &id,
                "method_not_found",
                &format!("t2code does not handle {method}"),
            );
            return;
        }
        let Ok(callback) = serde_json::from_value::<CallbackEntry>(params["callback"].clone())
        else {
            self.connection
                .respond_error(&id, "invalid_params", "the callback could not be read");
            return;
        };
        // The acknowledgement is what the server waits for before the answer arrives.
        let _ = self.connection.respond(
            &id,
            json!({ "callbackId": callback.callback_id, "accepted": true }),
        );
        if !callback.is_open() || self.pending.contains_key(&callback.callback_id) {
            // Settled, or delivered again after a resync: the app already shows it.
            return;
        }

        self.pending
            .insert(callback.callback_id.clone(), callback.clone());
        match callback.kind() {
            "approval" => {
                if let Some(request) = translate::approval_request(&callback) {
                    self.emit(RunEvent::ApprovalRequired(request)).await;
                }
            }
            "user_input" => {
                if let Some(request) = translate::elicitation_request(&callback) {
                    self.emit(RunEvent::ElicitationRequired(request)).await;
                }
            }
            _ => {}
        }
    }

    async fn handle_notification(&mut self, method: &str, params: Value) {
        match method {
            "history/entryAdded" => {
                if let Some(entry) = params.get("entry").cloned() {
                    self.store_entry(entry).await;
                }
            }
            "history/entryUpdated" => self.on_entry_updated(params).await,
            "session/snapshot" => self.on_snapshot(params).await,
            "session/updated" => self.on_session_updated(params).await,
            "session/statsUpdated" => self.on_stats(params).await,
            "turn/started" => self.on_turn_started(params).await,
            "turn/completed" => self.on_turn_completed(params).await,
            "warning" | "error" => {
                let text = server_message(&params);
                if !text.is_empty() {
                    self.emit(RunEvent::Diagnostic(text)).await;
                }
            }
            _ => {}
        }
    }

    async fn store_entry(&mut self, entry: Value) {
        let Some(id) = translate::entry_id(&entry).map(str::to_owned) else {
            return;
        };
        self.entries.insert(id, entry.clone());
        self.render_entry(entry).await;
    }

    async fn on_entry_updated(&mut self, params: Value) {
        let Some(entry_id) = params.get("entryId").and_then(Value::as_str) else {
            return;
        };
        let Some(operations) = params.get("patch").and_then(Value::as_array) else {
            return;
        };
        let Some(entry) = self.entries.get_mut(entry_id) else {
            return;
        };
        if patch::apply(entry, operations).is_err() {
            return;
        }
        let entry = entry.clone();
        self.render_entry(entry).await;
    }

    async fn on_snapshot(&mut self, params: Value) {
        let Ok(state) = serde_json::from_value::<SessionState>(params["state"].clone()) else {
            return;
        };
        let session = params["state"].get("session").cloned();
        if let Some(session) = session {
            let previous = std::mem::replace(&mut self.session, session);
            self.after_session_change(&previous).await;
        }
        for entry in state.history.unwrap_or_default() {
            let Some(id) = translate::entry_id(&entry).map(str::to_owned) else {
                continue;
            };
            if self.entries.get(&id) == Some(&entry) {
                continue;
            }
            self.entries.insert(id, entry.clone());
            self.render_entry(entry).await;
        }
    }

    async fn on_session_updated(&mut self, params: Value) {
        let Some(operations) = params.get("patch").and_then(Value::as_array) else {
            return;
        };
        let previous = self.session.clone();
        if patch::apply(&mut self.session, operations).is_err() {
            return;
        }
        self.after_session_change(&previous).await;
    }

    async fn after_session_change(&mut self, previous: &Value) {
        let session: Session = match serde_json::from_value(self.session.clone()) {
            Ok(session) => session,
            Err(_) => return,
        };
        let before: Session = serde_json::from_value(previous.clone()).unwrap_or_default();

        if before.name() != session.name() {
            self.emit(RunEvent::ThreadTitleChanged(session.name()))
                .await;
        }
        if previous.get("contextUsage") != self.session.get("contextUsage") {
            self.emit_usage().await;
        }
        if before.status.kind != session.status.kind {
            self.on_status(&session.status.kind, session.status.message.clone())
                .await;
        }
    }

    async fn on_status(&mut self, kind: &str, message: Option<String>) {
        match kind {
            "running" => {
                if self.owns_turn {
                    self.emit(RunEvent::Status(AgentStatus::Working)).await;
                }
            }
            "idle" | "archived" => self.finish_turn(RunOutcome::Succeeded).await,
            "failed" => {
                let error = message
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| format!("{} failed", self.display_name));
                self.finish_turn(RunOutcome::Failed(HarnessError::Other(error)))
                    .await;
            }
            // `blocked` means the server is waiting for a callback this session already
            // forwarded as an approval or a question, so the turn is still running.
            _ => {}
        }
    }

    async fn on_stats(&mut self, params: Value) {
        let Ok(stats) = serde_json::from_value::<Stats>(params["stats"].clone()) else {
            return;
        };
        self.stats = Some(stats);
        if let Some(window) = params.get("contextWindow").and_then(Value::as_u64) {
            self.context_window = Some(window);
        }
        self.emit_usage().await;
    }

    async fn emit_usage(&mut self) {
        let used = self
            .session
            .get("contextUsage")
            .and_then(|usage| serde_json::from_value::<protocol::Usage>(usage.clone()).ok())
            .map(|usage| usage.total_tokens)
            .or_else(|| self.stats.map(|stats| stats.context_tokens))
            .unwrap_or_default();
        let Some(size) = self.context_window.filter(|window| *window > 0) else {
            return;
        };
        let cost = self.stats.map(|stats| ContextCost {
            amount: stats.cost(),
            currency: "USD".to_owned(),
        });
        self.emit(RunEvent::ContextUsageUpdate(ContextUsage {
            used: used.max(0) as u64,
            size,
            cost,
        }))
        .await;
    }

    async fn on_turn_started(&mut self, params: Value) {
        let Ok(turn) = serde_json::from_value::<Turn>(params["turn"].clone()) else {
            return;
        };
        if self.active_turn.is_none() {
            self.active_turn = Some(turn.id);
        }
    }

    async fn on_turn_completed(&mut self, params: Value) {
        let Ok(turn) = serde_json::from_value::<Turn>(params["turn"].clone()) else {
            return;
        };
        if let Some(active) = &self.active_turn
            && *active != turn.id
        {
            return;
        }
        let outcome = match turn.status.as_str() {
            "failed" => RunOutcome::Failed(HarnessError::Other(
                turn.error
                    .map(|error| error.message)
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| format!("{} failed", self.display_name)),
            )),
            "interrupted" => RunOutcome::Cancelled,
            _ => RunOutcome::Succeeded,
        };
        self.finish_turn(outcome).await;
    }

    async fn finish_turn(&mut self, outcome: RunOutcome) {
        let owned = self.owns_turn;
        self.active_turn = None;
        self.owns_turn = false;
        if owned {
            self.emit(RunEvent::Finished(outcome)).await;
        }
    }

    /// Streams one entry's transcript items, removing the ones it no longer renders.
    async fn render_entry(&mut self, entry: Value) {
        let Some(id) = translate::entry_id(&entry).map(str::to_owned) else {
            return;
        };
        if let Some(text) = translate::assistant_text(&entry) {
            self.emit(RunEvent::AssistantMessage {
                item_id: id.into(),
                text,
            })
            .await;
            return;
        }
        if let Some(activity) = translate::reasoning_activity(&entry) {
            self.emit(RunEvent::Activity {
                item_id: id.into(),
                activity,
            })
            .await;
            return;
        }

        let activities = translate::entry_activities(&entry);
        if activities.is_empty() {
            return;
        }
        let mut item_ids = Vec::with_capacity(activities.len());
        for (item_id, activity) in activities {
            item_ids.push(item_id.clone());
            self.emit(RunEvent::Activity { item_id, activity }).await;
        }
        let previous = self
            .rendered
            .insert(id, item_ids.clone())
            .unwrap_or_default();
        for stale in previous {
            if !item_ids.contains(&stale) {
                self.emit(RunEvent::ActivityRemoved { item_id: stale })
                    .await;
            }
        }
    }
}

/// A server warning or error notification's text.
fn server_message(params: &Value) -> String {
    for key in ["message", "title", "description"] {
        if let Some(text) = params.get(key).and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return text.trim().to_owned();
        }
    }
    String::new()
}

/// The transcript of a stored thread, as `load_thread` reports it.
pub(crate) fn replay_thread(
    state: &SessionState,
    context_window: Option<u64>,
) -> (Vec<ThreadMessage>, Option<ContextUsage>, Option<String>) {
    let mut messages = Vec::new();
    for entry in state.history.clone().unwrap_or_default() {
        messages.extend(translate::replay_messages(&entry));
    }
    let used = state
        .session
        .context_usage
        .map(|usage| usage.total_tokens)
        .filter(|used| *used > 0);
    let usage = match (used, context_window) {
        (Some(used), Some(size)) if size > 0 => Some(ContextUsage {
            used: used as u64,
            size,
            cost: None,
        }),
        _ => None,
    };
    (messages, usage, state.session.name())
}

/// Milliseconds since the epoch, as the app server stamps its timestamps.
pub(crate) fn system_time(milliseconds: i64) -> Option<SystemTime> {
    let milliseconds = u64::try_from(milliseconds).ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(milliseconds))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use t2code_harness::{ApprovalDecision, PromptImage};
    use tokio::io::{
        AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf, duplex, split,
    };

    use super::*;

    type ServerLines = Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>;
    type ServerWriter = WriteHalf<tokio::io::DuplexStream>;

    /// The fake app server a test talks to over an in-memory duplex pipe.
    struct Mock {
        lines: ServerLines,
        writer: ServerWriter,
    }

    impl Mock {
        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
                .await
                .expect("the session sent a message")
                .unwrap()
                .expect("the session kept the connection open");
            serde_json::from_str(&line).expect("the session sent JSON")
        }

        async fn next_method(&mut self, method: &str) -> Value {
            let message = self.next().await;
            assert_eq!(message["method"], method, "unexpected message {message}");
            message
        }

        async fn reply(&mut self, request: &Value, result: Value) {
            self.writer
                .write_all(
                    format!(
                        "{}\n",
                        json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }

        async fn reply_error(&mut self, request: &Value, code: &str, message: &str) {
            self.writer
                .write_all(
                    format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "error": { "code": code, "message": message, "data": null },
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }

        async fn push(&mut self, method: &str, params: Value) {
            self.writer
                .write_all(
                    format!(
                        "{}\n",
                        json!({ "jsonrpc": "2.0", "method": method, "params": params })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }

        async fn request(&mut self, id: u64, method: &str, params: Value) {
            self.writer
                .write_all(
                    format!(
                        "{}\n",
                        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    }

    fn session_payload(id: &str, title: Option<&str>) -> Value {
        let mut session = json!({
            "id": id,
            "status": { "type": "idle" },
            "model": "mistral-large-4-0",
            "reasoningEffort": "high",
        });
        if let Some(title) = title {
            session["title"] = json!(title);
        }
        json!({
            "lastEventId": 3,
            "state": {
                "eventId": 3,
                "session": session,
                "history": [],
                "turns": [],
            },
        })
    }

    /// Opens a session over a duplex pipe, leaving the session ready for its first turn.
    async fn open(thread_id: &str) -> (SessionHandle, Mock) {
        let (client_io, server_io) = duplex(1 << 16);
        let (client_read, client_write) = split(client_io);
        let (server_read, server_write) = split(server_io);
        let handle = spawn_over(
            client_read,
            client_write,
            PathBuf::from("/tmp/project"),
            thread_id,
            "Mistral Vibe",
        );
        let mut mock = Mock {
            lines: BufReader::new(server_read).lines(),
            writer: server_write,
        };

        let initialize = mock.next_method("initialize").await;
        assert_eq!(initialize["params"]["clientInfo"]["name"], "t2code");
        assert_eq!(
            initialize["params"]["capabilities"]["callbackKinds"],
            json!(["approval", "user_input"])
        );
        mock.reply(
            &initialize,
            json!({
                "serverInfo": { "name": "vibe-app-server", "version": "3.2.3" },
                "protocolVersion": 1,
            }),
        )
        .await;

        let initialized = mock.next().await;
        assert_eq!(initialized["method"], "initialized");

        let resume = mock.next_method("session/resume").await;
        assert_eq!(resume["params"]["sessionId"], thread_id);
        assert_eq!(resume["params"]["agentConfig"]["cwd"], "/tmp/project");
        mock.reply_error(&resume, "not_found", "Session not found: thread-1")
            .await;

        let start = mock.next_method("session/start").await;
        assert_eq!(start["params"]["sessionId"], thread_id);
        mock.reply(
            &start,
            session_payload(thread_id, Some("Fix the flaky test")),
        )
        .await;

        let mut handle = handle;
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::ThreadTitleChanged(Some(title)) if title == "Fix the flaky test"
        ));

        (handle, mock)
    }

    async fn next_event(handle: &mut SessionHandle) -> RunEvent {
        tokio::time::timeout(Duration::from_secs(5), handle.next_event())
            .await
            .expect("the session emitted an event")
            .expect("the session stayed open")
    }

    fn prompt(text: &str) -> PromptInput {
        PromptInput {
            prompt: text.to_owned(),
            images: Vec::new(),
            model_settings: ModelSettings {
                model: None,
                reasoning_effort: None,
            },
        }
    }

    #[tokio::test]
    async fn starts_a_thread_the_app_server_does_not_hold_and_streams_its_turn() {
        let (handle, mut mock) = open("thread-1").await;

        let pending = tokio::spawn(async move {
            handle.send_prompt(prompt("Run the tests")).await.unwrap();
            handle
        });
        let start = mock.next_method("turn/start").await;
        assert_eq!(start["params"]["sessionId"], "thread-1");
        assert_eq!(
            start["params"]["message"],
            json!([{ "type": "text", "text": "Run the tests" }])
        );
        mock.reply(
            &start,
            json!({
                "lastEventId": 4,
                "turn": { "id": "turn-1", "sessionId": "thread-1", "status": "in_progress" },
            }),
        )
        .await;
        let mut handle = pending.await.unwrap();

        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Starting)
        ));
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Working)
        ));

        mock.push(
            "history/entryAdded",
            json!({
                "eventId": 5,
                "sessionId": "thread-1",
                "turnId": "turn-1",
                "entry": {
                    "id": "assistant-1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "Running" }],
                    "generationStatus": "in_progress",
                },
            }),
        )
        .await;
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::AssistantMessage { item_id, text }
                if item_id.as_str() == "assistant-1" && text == "Running"
        ));

        mock.push(
            "history/entryUpdated",
            json!({
                "eventId": 6,
                "sessionId": "thread-1",
                "entryId": "assistant-1",
                "patch": [
                    { "op": "append", "path": "/content/0/text", "value": " the tests." },
                    { "op": "replace", "path": "/generationStatus", "value": "completed" },
                ],
            }),
        )
        .await;
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::AssistantMessage { item_id, text }
                if item_id.as_str() == "assistant-1" && text == "Running the tests."
        ));

        mock.push(
            "session/statsUpdated",
            json!({
                "eventId": 7,
                "sessionId": "thread-1",
                "stats": {
                    "sessionPromptTokens": 1000,
                    "sessionCompletionTokens": 500,
                    "sessionCachedTokens": 0,
                    "inputPricePerMillion": 1.0,
                    "outputPricePerMillion": 2.0,
                    "contextTokens": 1500,
                },
                "contextWindow": 10_000,
            }),
        )
        .await;
        match next_event(&mut handle).await {
            RunEvent::ContextUsageUpdate(usage) => {
                assert_eq!(usage.used, 1500);
                assert_eq!(usage.size, 10_000);
                let cost = usage.cost.expect("the protocol prices the session");
                assert!((cost.amount - 0.002).abs() < 1e-9, "{cost:?}");
                assert_eq!(cost.currency, "USD");
            }
            other => panic!("unexpected event {other:?}"),
        }

        let session = json!({ "id": "thread-1", "status": { "type": "running" } });
        mock.push(
            "session/snapshot",
            json!({
                "eventId": 8,
                "sessionId": "thread-1",
                "state": { "eventId": 8, "session": session, "history": [] },
            }),
        )
        .await;
        mock.push(
            "session/updated",
            json!({
                "eventId": 9,
                "sessionId": "thread-1",
                "patch": [
                    { "op": "replace", "path": "/status/type", "value": "idle" },
                    { "op": "replace", "path": "/title", "value": "Fix the flaky test" },
                ],
            }),
        )
        .await;

        let mut titles = Vec::new();
        let outcome = loop {
            match next_event(&mut handle).await {
                RunEvent::ThreadTitleChanged(Some(title)) => titles.push(title),
                RunEvent::Finished(outcome) => break outcome,
                _ => {}
            }
        };
        assert_eq!(titles, ["Fix the flaky test"]);
        assert_eq!(outcome, RunOutcome::Succeeded);

        tokio::spawn(async move { handle.close().await });
        let stop = mock.next_method("session/stop").await;
        assert_eq!(stop["params"]["sessionId"], "thread-1");
        mock.reply(&stop, json!({ "closed": true })).await;
    }

    #[tokio::test]
    async fn reports_the_approval_it_forwards_and_the_answer_it_sends() {
        let (handle, mut mock) = open("thread-1").await;

        let pending = tokio::spawn(async move {
            handle
                .send_prompt(prompt("Delete the folder"))
                .await
                .unwrap();
            handle
        });
        let start = mock.next_method("turn/start").await;
        mock.reply(
            &start,
            json!({
                "turn": { "id": "turn-1", "sessionId": "thread-1", "status": "in_progress" },
            }),
        )
        .await;
        let mut handle = pending.await.unwrap();
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Starting)
        ));
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Working)
        ));

        mock.request(
            4,
            "callback/call",
            json!({
                "callback": {
                    "id": "approval-1",
                    "callbackId": "approval-1",
                    "sessionId": "thread-1",
                    "title": "Approve file_system.bash",
                    "detail": {
                        "kind": "approval",
                        "effect": {
                            "kind": "shell",
                            "toolName": "file_system.bash",
                            "display": { "summary": "bash: rm -rf build" },
                            "input": { "command": "rm -rf build" },
                        },
                        "choices": ["approve", "deny"],
                        "requiredPermissions": [],
                    },
                    "state": { "status": "open" },
                },
            }),
        )
        .await;

        let approval = next_event(&mut handle).await;
        let RunEvent::ApprovalRequired(request) = approval else {
            panic!("expected an approval, got {approval:?}");
        };
        assert_eq!(request.id, "approval-1");
        assert_eq!(request.description, "$ rm -rf build");

        // The acknowledgement the server waits for comes before the answer.
        let ack = mock.next().await;
        assert_eq!(ack["id"], 4);
        assert_eq!(ack["result"]["callbackId"], "approval-1");
        assert_eq!(ack["result"]["accepted"], true);

        handle
            .respond("approval-1".to_owned(), ApprovalDecision::Deny)
            .await
            .unwrap();
        let answer = mock.next_method("callback/result").await;
        assert_eq!(answer["params"]["sessionId"], "thread-1");
        assert_eq!(answer["params"]["result"]["callbackId"], "approval-1");
        assert_eq!(
            answer["params"]["result"]["output"],
            json!({ "type": "approval", "decision": { "type": "deny" } })
        );
        mock.reply(&answer, json!({ "accepted": true })).await;

        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::ApprovalResolved { id } if id == "approval-1"
        ));

        mock.push(
            "turn/completed",
            json!({
                "eventId": 10,
                "sessionId": "thread-1",
                "turn": { "id": "turn-1", "sessionId": "thread-1", "status": "completed" },
            }),
        )
        .await;
        assert_eq!(
            loop {
                if let RunEvent::Finished(outcome) = next_event(&mut handle).await {
                    break outcome;
                }
            },
            RunOutcome::Succeeded
        );

        tokio::spawn(async move { handle.close().await });
        let stop = mock.next_method("session/stop").await;
        mock.reply(&stop, json!({ "closed": true })).await;
    }

    #[tokio::test]
    async fn steers_into_the_running_turn_and_queues_behind_it() {
        let (handle, mut mock) = open("thread-1").await;

        let pending = tokio::spawn(async move {
            handle.send_prompt(prompt("Count to ten")).await.unwrap();
            handle
        });
        let start = mock.next_method("turn/start").await;
        mock.reply(
            &start,
            json!({
                "turn": { "id": "turn-1", "sessionId": "thread-1", "status": "in_progress" },
            }),
        )
        .await;
        let mut handle = pending.await.unwrap();
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Starting)
        ));
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Working)
        ));

        handle
            .follow_up(
                "steer-1".to_owned(),
                "Stop at five".to_owned(),
                Vec::new(),
                FollowUpDelivery::Steer,
            )
            .unwrap();
        let steer = mock.next_method("turn/steer").await;
        assert_eq!(steer["params"]["expectedTurnId"], "turn-1");
        assert_eq!(
            steer["params"]["message"],
            json!([{ "type": "text", "text": "Stop at five" }])
        );
        mock.reply(&steer, json!({ "accepted": true })).await;
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::FollowUpAccepted { id, text, delivery }
                if id == "steer-1" && text == "Stop at five" && delivery == FollowUpDelivery::Steer
        ));

        handle
            .follow_up(
                "queue-1".to_owned(),
                "Now summarise".to_owned(),
                Vec::new(),
                FollowUpDelivery::Queue,
            )
            .unwrap();
        let enqueue = mock.next_method("session/turn/enqueue").await;
        assert_eq!(enqueue["params"]["sessionId"], "thread-1");
        assert_eq!(
            enqueue["params"]["entries"],
            json!([{ "role": "user", "content": [{ "type": "text", "text": "Now summarise" }] }])
        );
        mock.reply(
            &enqueue,
            json!({ "queueItemId": "queued-1", "waits": true }),
        )
        .await;
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::FollowUpAccepted { id, delivery: FollowUpDelivery::Queue, .. }
                if id == "queue-1"
        ));

        // The two deliveries must not share one code path.
        handle.cancel_turn();
        let interrupt = mock.next_method("turn/interrupt").await;
        assert_eq!(interrupt["params"]["expectedTurnId"], "turn-1");
        mock.reply(&interrupt, json!({ "accepted": true })).await;
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Finished(RunOutcome::Cancelled)
        ));

        tokio::spawn(async move { handle.close().await });
        let stop = mock.next_method("session/stop").await;
        mock.reply(&stop, json!({ "closed": true })).await;
    }

    #[tokio::test]
    async fn rejects_a_steer_when_no_turn_is_running() {
        let (mut handle, mut mock) = open("thread-1").await;

        handle
            .follow_up(
                "steer-1".to_owned(),
                "Too early".to_owned(),
                Vec::new(),
                FollowUpDelivery::Steer,
            )
            .unwrap();
        match next_event(&mut handle).await {
            RunEvent::FollowUpRejected { id, error } => {
                assert_eq!(id, "steer-1");
                assert_eq!(
                    error,
                    HarnessError::Other("no run is currently in progress".to_owned())
                );
            }
            other => panic!("unexpected event {other:?}"),
        }

        tokio::spawn(async move { handle.close().await });
        let stop = mock.next_method("session/stop").await;
        mock.reply(&stop, json!({ "closed": true })).await;
    }

    #[tokio::test]
    async fn sends_the_model_a_prompt_asks_for_before_the_turn() {
        let (handle, mut mock) = open("thread-1").await;

        let pending = tokio::spawn(async move {
            handle
                .send_prompt(PromptInput {
                    prompt: "Use the bigger model".to_owned(),
                    images: vec![PromptImage {
                        mime_type: "image/png".to_owned(),
                        data: b"image".to_vec().into(),
                    }],
                    model_settings: ModelSettings {
                        model: Some("codestral-latest".to_owned()),
                        reasoning_effort: Some("max".to_owned()),
                    },
                })
                .await
                .unwrap();
            handle
        });

        let write = mock.next_method("config/model/write").await;
        assert_eq!(write["params"]["sessionId"], "thread-1");
        assert_eq!(write["params"]["modelAlias"], "codestral-latest");
        assert_eq!(write["params"]["reasoningEffort"], "max");
        assert_eq!(write["params"]["sessionOnly"], true);
        mock.reply(&write, json!({ "status": "applied" })).await;

        let start = mock.next_method("turn/start").await;
        assert_eq!(
            start["params"]["message"][0]["text"],
            "Use the bigger model"
        );
        assert_eq!(start["params"]["message"][1]["type"], "image");
        mock.reply(
            &start,
            json!({
                "turn": { "id": "turn-1", "sessionId": "thread-1", "status": "in_progress" },
            }),
        )
        .await;

        let mut handle = pending.await.unwrap();
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Starting)
        ));
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Working)
        ));

        // A resumed thread keeps the model the session already runs, so nothing is written.
        tokio::spawn(async move { handle.close().await });
        let stop = mock.next_method("session/stop").await;
        mock.reply(&stop, json!({ "closed": true })).await;
    }

    #[tokio::test]
    async fn reports_a_turn_the_server_failed() {
        let (handle, mut mock) = open("thread-1").await;

        let pending = tokio::spawn(async move {
            handle.send_prompt(prompt("Do it")).await.unwrap();
            handle
        });
        let start = mock.next_method("turn/start").await;
        mock.reply(
            &start,
            json!({
                "turn": { "id": "turn-1", "sessionId": "thread-1", "status": "in_progress" },
            }),
        )
        .await;
        let mut handle = pending.await.unwrap();
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Starting)
        ));
        assert!(matches!(
            next_event(&mut handle).await,
            RunEvent::Status(AgentStatus::Working)
        ));

        mock.push("turn/completed", json!({
            "eventId": 11,
            "sessionId": "thread-1",
            "turn": {
                "id": "turn-1",
                "sessionId": "thread-1",
                "status": "failed",
                "error": { "message": "the provider refused the call", "code": "backend_error" },
            },
        }))
        .await;

        let outcome = loop {
            if let RunEvent::Finished(outcome) = next_event(&mut handle).await {
                break outcome;
            }
        };
        assert_eq!(
            outcome,
            RunOutcome::Failed(HarnessError::Other(
                "the provider refused the call".to_owned()
            ))
        );

        tokio::spawn(async move { handle.close().await });
        let stop = mock.next_method("session/stop").await;
        mock.reply(&stop, json!({ "closed": true })).await;
    }
}
