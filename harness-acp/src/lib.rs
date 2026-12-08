//! Shared process and connection setup for ACP-backed harnesses.

use std::{
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client,
    schema::ProtocolVersion,
    v1::ConnectionTo,
    v1::schema::{
        ContentBlock, ContentChunk, DeleteSessionRequest, InitializeRequest, InitializeResponse,
        ListSessionsRequest, PermissionOptionKind, PromptResponse, RequestPermissionOutcome,
        RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
        SessionConfigKind, SessionConfigOptionCategory, SessionConfigOptionValue,
        SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, TextContent,
    },
    v1::{SessionMessage, SessionSetup},
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, AgentStatus, ApprovalDecision,
    ApprovalRequest, ApprovalResponse, Harness, HarnessError, HarnessModel, HarnessThread,
    ModelCatalog, ModelSettings, ReasoningEffort, RunEvent, RunHandle, RunOutcome, RunRequest,
    ThreadMessage, ThreadMessageContent,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Configuration for launching an ACP agent process.
#[derive(Clone, Debug)]
pub struct AcpHarness {
    id: &'static str,
    display_name: &'static str,
    command: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

impl AcpHarness {
    /// Creates an ACP harness that launches `command`.
    pub fn new(command: impl Into<PathBuf>) -> Self {
        Self {
            id: "acp",
            display_name: "ACP agent",
            command: command.into(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    /// Sets the identity exposed through the application harness trait.
    pub fn identity(mut self, id: &'static str, display_name: &'static str) -> Self {
        self.id = id;
        self.display_name = display_name;
        self
    }

    /// Appends arguments passed to the ACP agent process.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends arguments passed to the ACP agent process.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Appends environment variables passed to the ACP agent process.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Builds an ACP SDK process transport for this agent.
    pub fn agent(&self) -> anyhow::Result<AcpAgent> {
        let mut config = AcpAgentConfig::new(self.command.clone()).args(self.args.clone());
        for (key, value) in &self.env {
            config = config.env(key.clone(), value.clone());
        }
        Ok(AcpAgent::new(config))
    }

    /// Opens an ACP connection and runs `operation` with its typed v1 client.
    pub async fn with_connection<T, F, Fut>(&self, operation: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(ConnectionTo<Agent>, InitializeResponse) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        Client
            .v1()
            .connect_with(
                self.agent()?,
                |connection: ConnectionTo<Agent>| async move {
                    let initialized = connection
                        .send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    operation(connection, initialized).await.map_err(|error| {
                        agent_client_protocol::Error::internal_error().data(error.to_string())
                    })
                },
            )
            .await
            .map_err(Into::into)
    }

    /// Parses a shell-style command and arguments into an ACP harness.
    pub fn from_command(command: &str) -> anyhow::Result<Self> {
        let agent = AcpAgent::from_str(command)?;
        let config = agent.into_config();
        Ok(Self {
            id: "acp",
            display_name: "ACP agent",
            command: config.command().to_path_buf(),
            args: config.arguments().to_vec(),
            env: config
                .environment()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        })
    }
}

#[async_trait]
impl Harness for AcpHarness {
    fn id(&self) -> &'static str {
        self.id
    }

    fn display_name(&self) -> &'static str {
        self.display_name
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
        let agent = self.clone();
        let cwd = working_dir.to_path_buf();
        agent
            .with_connection(move |connection, initialize| async move {
                if initialize
                    .agent_capabilities
                    .session_capabilities
                    .list
                    .is_none()
                {
                    bail!("ACP agent does not support session/list")
                }
                let mut sessions = Vec::new();
                let mut cursor = None;
                let mut seen = HashSet::new();
                loop {
                    let page = connection
                        .send_request(
                            ListSessionsRequest::new()
                                .cwd(cwd.clone())
                                .cursor(cursor.take()),
                        )
                        .block_task()
                        .await?;
                    sessions.extend(page.sessions);
                    match page.next_cursor {
                        Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                        Some(_) => bail!("ACP agent repeated a session-list cursor"),
                        None => break,
                    }
                }
                Ok(sessions
                    .into_iter()
                    .map(|session| HarnessThread {
                        id: session.session_id.to_string(),
                        name: session.title.clone(),
                        preview: session.title.unwrap_or_default(),
                        working_dir: Some(session.cwd),
                        model: "unknown".to_owned(),
                        reasoning_effort: "default".to_owned(),
                    })
                    .collect())
            })
            .await
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        let thread = self
            .create_thread(working_dir, &ModelSettings::default())
            .await?;
        let agent = self.clone();
        let thread_id = thread.id.clone();
        let cwd = working_dir.to_path_buf();
        let catalog = agent
            .with_connection(move |connection, initialize| async move {
                if !initialize.agent_capabilities.load_session {
                    bail!("ACP agent does not support session/load")
                }
                let setup = connection
                    .load_session(thread_id, cwd)
                    .block_task()
                    .start_session()
                    .await?;
                let options = setup.response.config_options.unwrap_or_default();
                Ok(model_catalog(options))
            })
            .await;
        let deletion = self.delete_thread(working_dir, &thread.id).await;
        match (catalog, deletion) {
            (Ok(catalog), Ok(())) => Ok(catalog),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread> {
        let agent = self.clone();
        let cwd = working_dir.to_path_buf();
        let config = initial_config_options(settings);
        agent
            .with_connection(move |connection, _initialize| async move {
                let setup = connection
                    .build_session_from(
                        agent_client_protocol::v1::schema::NewSessionRequest::new(&cwd)
                            .config_options(config),
                    )
                    .block_task()
                    .start_session()
                    .await?;
                let response = setup.response;
                let catalog = model_catalog(response.config_options.unwrap_or_default());
                let (model, effort) = defaults(&catalog.default_settings);
                Ok(HarnessThread {
                    id: response.session_id.to_string(),
                    name: None,
                    preview: String::new(),
                    working_dir: Some(cwd),
                    model,
                    reasoning_effort: effort,
                })
            })
            .await
    }

    async fn delete_thread(&self, _working_dir: &Path, thread_id: &str) -> Result<()> {
        let agent = self.clone();
        let id = thread_id.to_owned();
        agent
            .with_connection(move |connection, initialize| async move {
                if initialize
                    .agent_capabilities
                    .session_capabilities
                    .delete
                    .is_none()
                {
                    bail!("ACP agent does not support session/delete")
                }
                connection
                    .send_request(DeleteSessionRequest::new(id))
                    .block_task()
                    .await?;
                Ok(())
            })
            .await
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
        let agent = self.clone();
        let id = thread_id.to_owned();
        let cwd = working_dir.to_path_buf();
        agent
            .with_connection(move |connection, initialize| async move {
                if !initialize.agent_capabilities.load_session {
                    bail!("ACP agent does not support session/load")
                }
                let SessionSetup { mut session, .. } = connection
                    .load_session(id, cwd)
                    .block_task()
                    .start_session()
                    .await?;
                let mut messages = Vec::new();
                loop {
                    let update =
                        tokio::time::timeout(Duration::from_millis(150), session.read_update())
                            .await;
                    let Ok(update) = update else { break };
                    match update? {
                        SessionMessage::Message(message) => {
                            if let Some(update) = message_notification(message).await? {
                                match update {
                                    SessionUpdate::UserMessageChunk(chunk) => {
                                        push_text(&mut messages, chunk, true)
                                    }
                                    SessionUpdate::AgentMessageChunk(chunk) => {
                                        push_text(&mut messages, chunk, false)
                                    }
                                    SessionUpdate::ToolCall(tool_call) => push_tool_activity(
                                        &mut messages,
                                        tool_call.tool_call_id.to_string(),
                                        tool_call.name.unwrap_or_else(|| tool_call.title.clone()),
                                        tool_call.raw_input.unwrap_or(serde_json::Value::Null),
                                        tool_call.raw_output.map(|output| output.to_string()),
                                        tool_status(tool_call.status),
                                    ),
                                    SessionUpdate::ToolCallUpdate(tool_call) => push_tool_activity(
                                        &mut messages,
                                        tool_call.tool_call_id.to_string(),
                                        tool_call.fields.name.unwrap_or_else(|| "Tool".to_owned()),
                                        tool_call
                                            .fields
                                            .raw_input
                                            .unwrap_or(serde_json::Value::Null),
                                        tool_call
                                            .fields
                                            .raw_output
                                            .map(|output| output.to_string()),
                                        tool_call.fields.status.map(tool_status).flatten(),
                                    ),
                                    _ => {}
                                }
                            }
                        }
                        SessionMessage::PromptResponse(_) => break,
                        _ => {}
                    }
                }
                Ok(messages)
            })
            .await
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (approval_tx, approval_rx) = mpsc::channel(8);
        let (follow_up_tx, follow_up_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let agent = self.clone();
        tokio::spawn(async move {
            let result = run_prompt(
                agent,
                request,
                event_tx.clone(),
                approval_rx,
                follow_up_rx,
                run_cancel.clone(),
            )
            .await;
            let outcome = match result {
                _ if run_cancel.is_cancelled() => RunOutcome::Cancelled,
                Ok(()) => RunOutcome::Succeeded,
                Err(error) => RunOutcome::Failed(HarnessError::Other(format!("{error:#}"))),
            };
            let _ = event_tx.send(RunEvent::Finished(outcome)).await;
        });
        Ok(RunHandle::new(event_rx, cancel, approval_tx, follow_up_tx))
    }
}

fn defaults(settings: &ModelSettings) -> (String, String) {
    (
        settings
            .model
            .clone()
            .unwrap_or_else(|| "unknown".to_owned()),
        settings
            .reasoning_effort
            .clone()
            .unwrap_or_else(|| "default".to_owned()),
    )
}

fn initial_config_options(
    settings: &ModelSettings,
) -> Vec<agent_client_protocol::v1::schema::InitialSessionConfigOption> {
    use agent_client_protocol::v1::schema::InitialSessionConfigOption;
    let mut options = Vec::new();
    if let Some(model) = &settings.model {
        options.push(InitialSessionConfigOption::new(
            "model",
            SessionConfigOptionValue::from(model.as_str()),
        ));
    }
    if let Some(effort) = &settings.reasoning_effort {
        options.push(InitialSessionConfigOption::new(
            "reasoning_effort",
            SessionConfigOptionValue::from(effort.as_str()),
        ));
    }
    options
}

async fn apply_session_settings(
    connection: &ConnectionTo<Agent>,
    session_id: agent_client_protocol::v1::schema::SessionId,
    options: Vec<agent_client_protocol::v1::schema::SessionConfigOption>,
    settings: &ModelSettings,
) -> Result<()> {
    let model_id = options.iter().find_map(|option| {
        (matches!(option.category, Some(SessionConfigOptionCategory::Model))
            || option.id.to_string() == "model")
            .then(|| option.id.clone())
    });
    let effort_id = options.iter().find_map(|option| {
        (matches!(
            option.category,
            Some(SessionConfigOptionCategory::ThoughtLevel)
        ) || option.id.to_string().contains("reason"))
        .then(|| option.id.clone())
    });
    if let (Some(model), Some(config_id)) = (&settings.model, model_id) {
        connection
            .send_request_to(
                Agent,
                SetSessionConfigOptionRequest::new(
                    session_id.clone(),
                    config_id,
                    SessionConfigOptionValue::from(model.as_str()),
                ),
            )
            .block_task()
            .await?;
    }
    if let (Some(effort), Some(config_id)) = (&settings.reasoning_effort, effort_id) {
        connection
            .send_request_to(
                Agent,
                SetSessionConfigOptionRequest::new(
                    session_id,
                    config_id,
                    SessionConfigOptionValue::from(effort.as_str()),
                ),
            )
            .block_task()
            .await?;
    }
    Ok(())
}

fn model_catalog(
    options: Vec<agent_client_protocol::v1::schema::SessionConfigOption>,
) -> ModelCatalog {
    let mut models = Vec::new();
    let mut default_settings = ModelSettings::default();
    for option in options {
        if let SessionConfigKind::Select(select) = option.kind {
            let id = option.id.to_string();
            let category = option.category;
            let values = match select.options {
                agent_client_protocol::v1::schema::SessionConfigSelectOptions::Ungrouped(
                    options,
                ) => options,
                agent_client_protocol::v1::schema::SessionConfigSelectOptions::Grouped(groups) => {
                    groups.into_iter().flat_map(|group| group.options).collect()
                }
                _ => Vec::new(),
            }
            .into_iter()
            .map(|item| (item.value.to_string(), item.name))
            .collect::<Vec<_>>();
            if matches!(category, Some(SessionConfigOptionCategory::Model)) || id == "model" {
                default_settings.model = Some(select.current_value.to_string());
                models.extend(values.into_iter().map(|(value, name)| HarnessModel {
                    id: value,
                    display_name: name,
                    reasoning_efforts: Vec::new(),
                    default_reasoning_effort: "default".to_owned(),
                }));
            } else if matches!(category, Some(SessionConfigOptionCategory::ThoughtLevel))
                || id.contains("reason")
            {
                default_settings.reasoning_effort = Some(select.current_value.to_string());
                let efforts = values
                    .into_iter()
                    .map(|(effort, description)| ReasoningEffort {
                        effort,
                        description,
                    })
                    .collect::<Vec<_>>();
                for model in &mut models {
                    model.reasoning_efforts = efforts.clone();
                    model.default_reasoning_effort = default_settings
                        .reasoning_effort
                        .clone()
                        .unwrap_or_default();
                }
            }
        }
    }
    ModelCatalog {
        models,
        default_settings,
    }
}

fn push_text(messages: &mut Vec<ThreadMessage>, chunk: ContentChunk, user: bool) {
    if let ContentBlock::Text(text) = chunk.content {
        let content = if user {
            ThreadMessageContent::User {
                text: text.text,
                images: Vec::new(),
            }
        } else {
            ThreadMessageContent::Assistant { text: text.text }
        };
        let id = chunk
            .message_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| format!("message-{}", messages.len()));
        if let Some(existing) = messages
            .iter_mut()
            .find(|message| message.id.as_str() == id)
        {
            match (&mut existing.content, content) {
                (
                    ThreadMessageContent::User { text, .. },
                    ThreadMessageContent::User { text: delta, .. },
                ) => text.push_str(&delta),
                (
                    ThreadMessageContent::Assistant { text },
                    ThreadMessageContent::Assistant { text: delta },
                ) => text.push_str(&delta),
                _ => {}
            }
        } else {
            messages.push(ThreadMessage {
                id: id.into(),
                content,
            });
        }
    }
}

fn tool_status(
    status: agent_client_protocol::v1::schema::ToolCallStatus,
) -> Option<ActivityStatus> {
    use agent_client_protocol::v1::schema::ToolCallStatus;
    match status {
        ToolCallStatus::InProgress => Some(ActivityStatus::Running),
        ToolCallStatus::Completed => Some(ActivityStatus::Completed),
        ToolCallStatus::Failed => Some(ActivityStatus::Failed),
        ToolCallStatus::Pending => None,
        _ => None,
    }
}

fn push_tool_activity(
    messages: &mut Vec<ThreadMessage>,
    id: String,
    name: String,
    input: serde_json::Value,
    output: Option<String>,
    status: Option<ActivityStatus>,
) {
    let activity = AgentActivity {
        status,
        kind: AgentActivityKind::ToolCall {
            name,
            input,
            output,
        },
    };
    if let Some(existing) = messages
        .iter_mut()
        .find(|message| message.id.as_str() == id)
    {
        existing.content = ThreadMessageContent::Activity(activity);
    } else {
        messages.push(ThreadMessage {
            id: id.into(),
            content: ThreadMessageContent::Activity(activity),
        });
    }
}

async fn process_run_dispatch(
    message: agent_client_protocol::v1::Dispatch,
    events: &mpsc::Sender<RunEvent>,
    approvals: &mut mpsc::Receiver<ApprovalResponse>,
    cancel: CancellationToken,
) -> Result<Option<SessionUpdate>> {
    use agent_client_protocol::util::MatchDispatch;
    let mut update = None;
    MatchDispatch::new(message.into_raw())
        .if_request(async |request: RequestPermissionRequest, responder| {
            let id = request.tool_call.tool_call_id.to_string();
            let description = request
                .tool_call
                .fields
                .title
                .clone()
                .unwrap_or_else(|| "Codex requested permission".to_owned());
            events
                .send(RunEvent::ApprovalRequired(ApprovalRequest {
                    id: id.clone(),
                    description,
                }))
                .await
                .map_err(|error| {
                    agent_client_protocol::Error::internal_error().data(error.to_string())
                })?;
            let decision = tokio::select! {
                _ = cancel.cancelled() => None,
                decision = approvals.recv() => decision,
            };
            let decision_kind = decision.as_ref().map(|response| response.decision);
            let option = request.options.iter().find(|option| {
                matches!(
                    (decision_kind, option.kind),
                    (
                        Some(ApprovalDecision::Allow),
                        PermissionOptionKind::AllowOnce
                    ) | (
                        Some(ApprovalDecision::Allow),
                        PermissionOptionKind::AllowAlways
                    ) | (
                        Some(ApprovalDecision::Deny),
                        PermissionOptionKind::RejectOnce
                    ) | (
                        Some(ApprovalDecision::Deny),
                        PermissionOptionKind::RejectAlways
                    )
                )
            });
            let outcome = option
                .map(|option| {
                    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                        option.option_id.clone(),
                    ))
                })
                .unwrap_or(RequestPermissionOutcome::Cancelled);
            responder.respond(RequestPermissionResponse::new(outcome))?;
            if let Some(response) = decision {
                events
                    .send(RunEvent::ApprovalResolved { id: response.id })
                    .await
                    .map_err(|error| {
                        agent_client_protocol::Error::internal_error().data(error.to_string())
                    })?;
            }
            Ok(())
        })
        .await
        .if_notification(async |notification: SessionNotification| {
            update = Some(notification.update);
            Ok(())
        })
        .await
        .otherwise_ignore()?;
    Ok(update)
}

async fn message_notification(
    message: agent_client_protocol::v1::Dispatch,
) -> Result<Option<SessionUpdate>> {
    use agent_client_protocol::util::MatchDispatch;
    let mut update = None;
    MatchDispatch::new(message.into_raw())
        .if_notification(async |notification: SessionNotification| {
            update = Some(notification.update);
            Ok(())
        })
        .await
        .otherwise_ignore()?;
    Ok(update)
}

async fn run_prompt(
    agent: AcpHarness,
    request: RunRequest,
    events: mpsc::Sender<RunEvent>,
    mut approvals: mpsc::Receiver<ApprovalResponse>,
    mut follow_ups: mpsc::Receiver<t2code_harness::FollowUpRequest>,
    cancel: CancellationToken,
) -> Result<()> {
    let _ = events.send(RunEvent::Status(AgentStatus::Starting)).await;
    let (image_data, prompt) = (request.images, request.prompt);
    let result = agent.with_connection(move |connection, initialize| async move {
        if !initialize.agent_capabilities.load_session {
            bail!("ACP agent does not support session/load")
        }
        let setup = connection
            .load_session(request.thread_id, request.working_dir)
            .block_task()
            .start_session()
            .await?;
        apply_session_settings(
            setup.session.connection(),
            setup.session.session_id().clone(),
            setup.response.config_options.unwrap_or_default(),
            &request.model_settings,
        )
        .await?;
        let mut session = setup.session;
        let mut blocks = vec![ContentBlock::Text(TextContent::new(prompt))];
        for image in image_data {
            use base64::Engine;
            let data = base64::engine::general_purpose::STANDARD.encode(&image.data);
            blocks.push(serde_json::from_value(serde_json::json!({
                "type": "image", "data": data, "mimeType": image.mime_type
            }))?);
        }
        session.send_prompt_blocks(blocks)?;
        let _ = events.send(RunEvent::Status(AgentStatus::Working)).await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    session.connection().send_notification_to(
                        Agent,
                        agent_client_protocol::v1::schema::CancelNotification::new(session.session_id().clone()),
                    )?;
                    return Ok(());
                }
                Some(follow_up) = follow_ups.recv() => {
                    session.send_prompt(&follow_up.text)?;
                    let _ = events.send(RunEvent::FollowUpAccepted { id: follow_up.id, text: follow_up.text }).await;
                }
                Some(_approval) = approvals.recv() => {}
                update = session.read_update() => {
                    match update? {
                        SessionMessage::Message(message) => {
                            if let Some(update) = process_run_dispatch(
                                message,
                                &events,
                                &mut approvals,
                                cancel.clone(),
                            ).await? {
                                match update {
                                    SessionUpdate::AgentMessageChunk(chunk) => {
                                        if let ContentBlock::Text(text) = chunk.content {
                                            let id = chunk.message_id.map(|id| id.to_string()).unwrap_or_else(|| "assistant".to_owned()).into();
                                            events.send(RunEvent::AssistantTextDelta { item_id: id, delta: text.text }).await?;
                                        }
                                    }
                                    SessionUpdate::ToolCall(tool_call) => {
                                        let activity = AgentActivity {
                                            status: tool_status(tool_call.status),
                                            kind: AgentActivityKind::ToolCall {
                                                name: tool_call.name.unwrap_or_else(|| tool_call.title.clone()),
                                                input: tool_call.raw_input.unwrap_or(serde_json::Value::Null),
                                                output: tool_call.raw_output.map(|output| output.to_string()),
                                            },
                                        };
                                        events.send(RunEvent::Activity {
                                            item_id: tool_call.tool_call_id.to_string().into(),
                                            activity,
                                        }).await?;
                                    }
                                    SessionUpdate::ToolCallUpdate(tool_call) => {
                                        let activity = AgentActivity {
                                            status: tool_call.fields.status.map(tool_status).flatten(),
                                            kind: AgentActivityKind::ToolCall {
                                                name: tool_call.fields.name.unwrap_or_else(|| "Tool".to_owned()),
                                                input: tool_call.fields.raw_input.unwrap_or(serde_json::Value::Null),
                                                output: tool_call.fields.raw_output.map(|output| output.to_string()),
                                            },
                                        };
                                        events.send(RunEvent::Activity {
                                            item_id: tool_call.tool_call_id.to_string().into(),
                                            activity,
                                        }).await?;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        SessionMessage::PromptResponse(response) => {
                            let PromptResponse { .. } = response?;
                            return Ok(())
                        }
                        _ => {}
                    }
                }
            }
        }
    }).await;
    result.context("ACP run failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_agent_process_configuration() {
        let harness = AcpHarness::new("agent")
            .arg("--stdio")
            .env("AGENT_MODE", "test");
        let agent = harness.agent().unwrap();
        assert_eq!(agent.config().command(), std::path::Path::new("agent"));
        assert_eq!(agent.config().arguments(), &["--stdio"]);
        assert_eq!(
            agent.config().environment().get("AGENT_MODE").unwrap(),
            "test"
        );
    }

    #[test]
    fn maps_acp_model_and_effort_options_into_the_harness_catalog() {
        let options = serde_json::from_value(json!([
            {
                "id": "model",
                "name": "Model",
                "type": "select",
                "currentValue": "model-a",
                "category": "model",
                "options": [
                    {"value": "model-a", "name": "Model A"},
                    {"value": "model-b", "name": "Model B"}
                ]
            },
            {
                "id": "reasoning_effort",
                "name": "Reasoning effort",
                "type": "select",
                "currentValue": "medium",
                "category": "thought_level",
                "options": [
                    {"value": "low", "name": "Low"},
                    {"value": "medium", "name": "Medium"}
                ]
            }
        ]))
        .unwrap();

        let catalog = model_catalog(options);
        assert_eq!(catalog.default_settings.model.as_deref(), Some("model-a"));
        assert_eq!(
            catalog.default_settings.reasoning_effort.as_deref(),
            Some("medium")
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].display_name, "Model A");
        assert_eq!(catalog.models[0].reasoning_efforts.len(), 2);
    }

    #[test]
    fn appends_streamed_text_chunks_to_the_same_transcript_message() {
        let mut messages = Vec::new();
        push_text(
            &mut messages,
            ContentChunk::new(ContentBlock::Text(TextContent::new("hello ")))
                .message_id("message-1"),
            false,
        );
        push_text(
            &mut messages,
            ContentChunk::new(ContentBlock::Text(TextContent::new("world")))
                .message_id("message-1"),
            false,
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::Assistant {
                text: "hello world".to_owned()
            }
        );
    }
}
