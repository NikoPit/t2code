use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, SessionNotification, SessionUpdate,
};
use anyhow::Result;
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ThreadMessage, ThreadMessageContent,
};

pub(super) fn push_text(messages: &mut Vec<ThreadMessage>, chunk: ContentChunk, user: bool) {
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

pub(super) fn tool_status(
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

pub(super) fn push_tool_activity(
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

pub(super) async fn message_notification(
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
