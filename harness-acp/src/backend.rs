use std::{collections::HashSet, path::Path, time::Duration};

use agent_client_protocol::{
    v1::schema::{DeleteSessionRequest, ListSessionsRequest, SessionUpdate},
    v1::{SessionMessage, SessionSetup},
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessError, HarnessThread, ModelCatalog, ModelSettings, RunEvent, RunHandle,
    RunOutcome, RunRequest, ThreadMessage,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    models::{defaults, initial_config_options, model_catalog},
    process::AcpHarness,
    run::run_prompt,
    transcript::{message_notification, push_text, push_tool_activity, tool_status},
};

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
