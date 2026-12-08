use agent_client_protocol::{
    Agent,
    v1::SessionMessage,
    v1::schema::{
        ContentBlock, PermissionOptionKind, PromptResponse, RequestPermissionOutcome,
        RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
        SessionNotification, SessionUpdate, TextContent,
    },
};
use anyhow::{Context, Result, bail};
use t2code_harness::{
    AgentActivity, AgentActivityKind, AgentStatus, ApprovalDecision, ApprovalRequest,
    ApprovalResponse, RunEvent, RunRequest,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{models::apply_session_settings, process::AcpHarness, transcript::tool_status};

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

pub(super) async fn run_prompt(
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
