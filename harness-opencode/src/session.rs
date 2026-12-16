//! The long-lived session task: one server child, one event stream, and many prompt turns.
//!
//! The OpenCode server exposes the events of every session the instance knows about on a single
//! stream, so the task filters them by session id and treats a closed stream as the end of the
//! session: without it the harness cannot observe a turn, so the turn fails and the session ends.

use std::{collections::HashMap, path::Path};

use anyhow::{Result, anyhow, bail};
use t2code_harness::{
    AgentStatus, ApprovalDecision, ApprovalRequest, ElicitationAction, FollowUpDelivery,
    FollowUpRequest, HarnessError, PromptInput, RunEvent, RunOutcome, SessionCommand,
    SessionHandle,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    api::{Client, PromptRequest},
    http::SseStream,
    protocol::{Event, MessageInfo, ModelRef, Permission, QuestionRequest},
    server::{Server, ServerConfig},
    translate::{self, Reducer},
};

/// Everything a session needs to reach the server it belongs to.
pub(crate) struct SessionConfig {
    pub(crate) server: ServerConfig,
    pub(crate) display_name: &'static str,
}

/// A pending approval, kept until the app answers it.
struct PendingApproval {
    permission_id: String,
}

/// A pending question, kept until the app answers it.
struct PendingQuestion {
    request: QuestionRequest,
}

/// Opens a session for `thread_id`, starting a server when none answers yet.
pub(crate) async fn open(
    config: &SessionConfig,
    working_dir: &Path,
    thread_id: &str,
) -> Result<SessionHandle> {
    let server = config.server.connect(working_dir).await?;
    let client = server.client(working_dir);
    // Open the stream before returning so events of the first turn cannot slip past.
    let stream = client.events().await?;

    let (event_tx, event_rx) = mpsc::channel(256);
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let display_name = config.display_name;
    let thread_id = thread_id.to_owned();

    tokio::spawn(async move {
        Session {
            server,
            client,
            stream,
            display_name,
            events: event_tx,
            session_id: (!thread_id.trim().is_empty()).then_some(thread_id),
            reducer: Reducer::default(),
            turn_active: false,
            approvals: HashMap::new(),
            questions: HashMap::new(),
            next_request_id: 0,
            message_roles: HashMap::new(),
        }
        .run(command_rx, task_shutdown)
        .await;
    });

    Ok(SessionHandle::new(event_rx, command_tx, shutdown))
}

struct Session {
    /// Holds the server child alive for as long as the session lives.
    #[allow(dead_code)]
    server: Server,
    client: Client,
    stream: SseStream,
    display_name: &'static str,
    events: mpsc::Sender<RunEvent>,
    session_id: Option<String>,
    reducer: Reducer,
    turn_active: bool,
    approvals: HashMap<String, PendingApproval>,
    questions: HashMap<String, PendingQuestion>,
    next_request_id: u64,
    /// Role of every message the server announced, so prompt parts are not replayed as replies.
    message_roles: HashMap<String, Role>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
}

/// What the command loop should do after a command was handled.
enum CommandOutcome {
    Continue,
    Close(Option<tokio::sync::oneshot::Sender<()>>),
}

impl Session {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<SessionCommand>,
        shutdown: CancellationToken,
    ) {
        let mut close_done = None;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = self.events.closed() => break,
                command = commands.recv() => {
                    let command = match command {
                        Some(command) => command,
                        None => break,
                    };
                    if let CommandOutcome::Close(done) = self.handle_command(command).await {
                        close_done = done;
                        break;
                    }
                }
                event = self.stream.next_event() => {
                    match event {
                        Ok(Some(event)) => self.handle_event(event.data.as_bytes()).await,
                        Ok(None) => {
                            self.end_stream("the OpenCode event stream closed").await;
                            break;
                        }
                        Err(error) => {
                            self.end_stream(&format!("the OpenCode event stream failed: {error:#}")).await;
                            break;
                        }
                    }
                }
            }
        }

        self.resolve_pending().await;
        if let Some(done) = close_done {
            let _ = done.send(());
        }
    }

    async fn handle_command(&mut self, command: SessionCommand) -> CommandOutcome {
        match command {
            SessionCommand::Prompt { input, ack } => {
                let result = self.start_turn(input).await;
                let _ = ack.send(result);
                CommandOutcome::Continue
            }
            SessionCommand::FollowUp(request) => {
                self.follow_up(request).await;
                CommandOutcome::Continue
            }
            SessionCommand::Approval(response) => {
                self.respond_to_approval(response.id, response.decision)
                    .await;
                CommandOutcome::Continue
            }
            SessionCommand::Elicitation(response) => {
                self.respond_to_elicitation(response.id, response.action)
                    .await;
                CommandOutcome::Continue
            }
            SessionCommand::CancelTurn => {
                self.cancel_turn().await;
                CommandOutcome::Continue
            }
            SessionCommand::Fork { ack } => {
                let result = self.fork().await;
                let _ = ack.send(result);
                CommandOutcome::Continue
            }
            SessionCommand::Close { done } => CommandOutcome::Close(Some(done)),
        }
    }

    async fn start_turn(&mut self, input: PromptInput) -> Result<()> {
        if self.turn_active {
            bail!(HarnessError::ThreadBusy);
        }
        let model = input
            .model_settings
            .model
            .as_deref()
            .and_then(ModelRef::parse);
        let variant = input
            .model_settings
            .reasoning_effort
            .clone()
            .filter(|variant| !variant.trim().is_empty());
        let session_id = self.ensure_session(model.clone(), variant.clone()).await?;

        let request = PromptRequest {
            text: &input.prompt,
            images: &input.images,
            model,
            variant,
        };
        self.client.prompt_async(&session_id, &request).await?;

        self.turn_active = true;
        self.reducer.begin_turn();
        self.send(RunEvent::Status(AgentStatus::Working)).await;
        Ok(())
    }

    /// Returns the session this turn belongs to, creating one when the thread was never stored.
    async fn ensure_session(
        &mut self,
        model: Option<ModelRef>,
        variant: Option<String>,
    ) -> Result<String> {
        if let Some(session_id) = &self.session_id {
            return Ok(session_id.clone());
        }
        let session = self
            .client
            .create_session(None, model.as_ref(), variant.as_deref())
            .await?;
        self.send(RunEvent::ThreadIdChanged(session.id.clone()))
            .await;
        if let Some(title) = session.title() {
            self.send(RunEvent::ThreadTitleChanged(Some(title))).await;
        }
        self.session_id = Some(session.id.clone());
        Ok(session.id)
    }

    async fn follow_up(&mut self, request: FollowUpRequest) {
        let FollowUpRequest {
            id, text, images, ..
        } = request;
        // The requested delivery is never confirmed as `Steer`: OpenCode has no way to inject into
        // an in-flight request, so a message sent now is queued in the session and read later.
        let result: Result<()> = async {
            let Some(session_id) = self.session_id.clone() else {
                bail!("the OpenCode session has not been created yet");
            };
            if !self.turn_active {
                bail!("no run is currently in progress");
            }
            self.client
                .prompt_async(
                    &session_id,
                    &PromptRequest {
                        text: &text,
                        images: &images,
                        model: None,
                        variant: None,
                    },
                )
                .await
        }
        .await;

        let event = match result {
            Ok(()) => RunEvent::FollowUpAccepted {
                id,
                text,
                delivery: FollowUpDelivery::Queue,
            },
            Err(error) => RunEvent::FollowUpRejected {
                id,
                error: classify(error),
            },
        };
        self.send(event).await;
    }

    async fn respond_to_approval(&mut self, id: String, decision: ApprovalDecision) {
        let Some(pending) = self.approvals.remove(&id) else {
            return;
        };
        let allow = matches!(decision, ApprovalDecision::Allow);
        let result = match &self.session_id {
            Some(session_id) => {
                self.client
                    .reply_permission(session_id, &pending.permission_id, allow)
                    .await
            }
            None => Ok(()),
        };
        if let Err(error) = result {
            self.send(RunEvent::Diagnostic(format!(
                "could not answer the {} permission request: {error:#}",
                self.display_name
            )))
            .await;
        }
        self.send(RunEvent::ApprovalResolved { id }).await;
    }

    async fn respond_to_elicitation(&mut self, id: String, action: ElicitationAction) {
        let Some(pending) = self.questions.remove(&id) else {
            return;
        };
        let result = match action {
            ElicitationAction::Accept(values) => {
                let answers = translate::question_answers(pending.request.questions.len(), &values);
                self.client
                    .reply_question(&pending.request.id, answers)
                    .await
            }
            ElicitationAction::Decline | ElicitationAction::Cancel => {
                self.client.reject_question(&pending.request.id).await
            }
        };
        if let Err(error) = result {
            self.send(RunEvent::Diagnostic(format!(
                "could not answer the {} question: {error:#}",
                self.display_name
            )))
            .await;
        }
        self.send(RunEvent::ElicitationResolved { id }).await;
    }

    async fn cancel_turn(&mut self) {
        if let Some(session_id) = self.session_id.clone()
            && let Err(error) = self.client.abort(&session_id).await
        {
            self.send(RunEvent::Diagnostic(format!(
                "could not abort the {} turn: {error:#}",
                self.display_name
            )))
            .await;
        }
        self.resolve_pending().await;
        if self.turn_active {
            self.turn_active = false;
            for event in self.reducer.finish_turn() {
                self.send(event).await;
            }
            self.send(RunEvent::Finished(RunOutcome::Cancelled)).await;
        }
    }

    async fn fork(&mut self) -> Result<String> {
        if self.turn_active {
            bail!(HarnessError::ThreadBusy);
        }
        let Some(session_id) = self.session_id.clone() else {
            bail!("the OpenCode session has not been created yet");
        };
        let session = self.client.fork_session(&session_id).await?;
        Ok(session.id)
    }

    async fn handle_event(&mut self, data: &[u8]) {
        let Ok(event) = serde_json::from_slice::<Event>(data) else {
            return;
        };
        if let Some(session_id) = event.session_id() {
            match self.session_id.as_deref() {
                Some(current) if current == session_id => {}
                _ => return,
            }
        }

        match event.kind.as_str() {
            "message.updated" => {
                if let Some(info) = event.field::<MessageInfo>("info")
                    && !info.id.is_empty()
                {
                    let role = if info.is_user() {
                        Some(Role::User)
                    } else if info.is_assistant() {
                        Some(Role::Assistant)
                    } else {
                        None
                    };
                    if let Some(role) = role {
                        self.message_roles.insert(info.id, role);
                    }
                }
            }
            "message.removed" => {
                if let Some(message_id) = event.string("messageID") {
                    self.message_roles.remove(message_id);
                }
            }
            "message.part.updated" => {
                let Some(part) = event.field::<crate::protocol::Part>("part") else {
                    return;
                };
                if self.is_user_part(part.message_id()) {
                    return;
                }
                for run_event in self.reducer.part_updated(part) {
                    self.send(run_event).await;
                }
            }
            "message.part.delta" => {
                if self.is_user_part(event.string("messageID")) {
                    return;
                }
                let part_id = event.string("partID").unwrap_or_default();
                let field = event.string("field").unwrap_or_default();
                let delta = event.string("delta").unwrap_or_default();
                for run_event in self.reducer.part_delta(part_id, field, delta) {
                    self.send(run_event).await;
                }
            }
            "message.part.removed" => {
                let part_id = event.string("partID").unwrap_or_default();
                for run_event in self.reducer.part_removed(part_id) {
                    self.send(run_event).await;
                }
            }
            "session.idle" => self.finish_turn(RunOutcome::Succeeded).await,
            "session.status" => self.handle_status(&event).await,
            "session.updated" => {
                if let Some(title) = event
                    .field::<crate::protocol::Session>("info")
                    .and_then(|session| session.title())
                {
                    self.send(RunEvent::ThreadTitleChanged(Some(title))).await;
                }
            }
            "session.error" => {
                let message = error_text(&event);
                self.send(RunEvent::Diagnostic(message.clone())).await;
                self.finish_turn(RunOutcome::Failed(HarnessError::Other(message)))
                    .await;
            }
            "permission.asked" => self.handle_permission(&event).await,
            "question.asked" => self.handle_question(&event).await,
            _ => {}
        }
    }

    /// Whether a part belongs to the prompt the user sent, which the app already shows.
    fn is_user_part(&self, message_id: Option<&str>) -> bool {
        message_id
            .and_then(|message_id| self.message_roles.get(message_id))
            .is_some_and(|role| *role == Role::User)
    }

    async fn handle_status(&mut self, event: &Event) {
        match event.string("status/type") {
            Some("busy") => {
                if self.turn_active {
                    self.send(RunEvent::Status(AgentStatus::Working)).await;
                }
            }
            Some("retry") => {
                let message = event
                    .string("status/message")
                    .map(str::to_owned)
                    .unwrap_or_else(|| "Retrying".to_owned());
                self.send(RunEvent::Status(AgentStatus::Custom {
                    text: message,
                    show_spinner: true,
                }))
                .await;
            }
            Some("idle") => self.finish_turn(RunOutcome::Succeeded).await,
            _ => {}
        }
    }

    async fn handle_permission(&mut self, event: &Event) {
        let Some(permission) = event.payload::<Permission>() else {
            return;
        };
        self.next_request_id += 1;
        let id = self.next_request_id.to_string();
        let description = translate::approval_description(&permission, None);
        self.approvals.insert(
            id.clone(),
            PendingApproval {
                permission_id: permission.id.clone(),
            },
        );
        self.send(RunEvent::ApprovalRequired(ApprovalRequest {
            id,
            description,
        }))
        .await;
    }

    async fn handle_question(&mut self, event: &Event) {
        let Some(request) = event.payload::<QuestionRequest>() else {
            return;
        };
        self.next_request_id += 1;
        let id = self.next_request_id.to_string();
        let Some(elicitation) = translate::elicitation_request(id.clone(), &request) else {
            // A question with no fields cannot be answered; rejecting keeps the agent moving.
            if let Err(error) = self.client.reject_question(&request.id).await {
                self.send(RunEvent::Diagnostic(format!(
                    "could not reject the {} question: {error:#}",
                    self.display_name
                )))
                .await;
            }
            return;
        };
        self.questions.insert(id, PendingQuestion { request });
        self.send(RunEvent::ElicitationRequired(elicitation)).await;
    }

    async fn finish_turn(&mut self, outcome: RunOutcome) {
        if !self.turn_active {
            return;
        }
        self.turn_active = false;
        for event in self.reducer.finish_turn() {
            self.send(event).await;
        }
        self.resolve_pending().await;
        self.send(RunEvent::Finished(outcome)).await;
    }

    /// Reports activities the app can no longer answer, so its UI stops waiting on them.
    async fn resolve_pending(&mut self) {
        for id in std::mem::take(&mut self.approvals).into_keys() {
            self.send(RunEvent::ApprovalResolved { id }).await;
        }
        for id in std::mem::take(&mut self.questions).into_keys() {
            self.send(RunEvent::ElicitationResolved { id }).await;
        }
    }

    /// The event stream is the session's only source of turn updates, so losing it ends the turn.
    async fn end_stream(&mut self, message: &str) {
        self.send(RunEvent::Diagnostic(message.to_owned())).await;
        if self.turn_active {
            self.turn_active = false;
            for event in self.reducer.finish_turn() {
                self.send(event).await;
            }
            self.send(RunEvent::Finished(RunOutcome::Failed(
                HarnessError::Disconnected,
            )))
            .await;
        }
        self.resolve_pending().await;
    }

    async fn send(&self, event: RunEvent) {
        let _ = self.events.send(event).await;
    }
}

fn error_text(event: &Event) -> String {
    let message = event
        .string("error/data/message")
        .or_else(|| event.string("error/message"))
        .or_else(|| event.string("error/name"))
        .map(str::trim)
        .filter(|message| !message.is_empty());
    match message {
        Some(message) => message.to_owned(),
        None => "the OpenCode session reported an error".to_owned(),
    }
}

/// Classifies an error into the backend-independent failures the app presents.
pub(crate) fn classify(error: anyhow::Error) -> HarnessError {
    if let Some(known) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<HarnessError>().cloned())
    {
        return known;
    }
    if error
        .chain()
        .any(|cause| cause.is::<tokio::time::error::Elapsed>())
    {
        return HarnessError::Timeout;
    }
    let message = error
        .chain()
        .map(ToString::to_string)
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(": ");
    if message.is_empty() {
        HarnessError::Other(anyhow!("the OpenCode request failed").to_string())
    } else {
        HarnessError::Other(message)
    }
}
