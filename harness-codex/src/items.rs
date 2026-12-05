use base64::{Engine, prelude::BASE64_STANDARD};
use codex_codes::{ThreadItem, ThreadItemPayload, UserInput, UserInputImageReference};
use t2code_harness::{
    AgentActivity, AgentActivityKind, PromptImage, ThreadMessage, ThreadMessageContent,
    TranscriptMessageId,
};

use super::activity::{
    command_status, display_command, file_change_activities, mcp_output, mcp_status,
};

/// Converts a Codex item to the shared message model used by history and live updates.
pub(super) fn normalize_item(item: ThreadItem) -> Vec<ThreadMessage> {
    let (id, content) = match item.payload {
        ThreadItemPayload::UserMessage { id, content, .. } => {
            let text = content
                .iter()
                .filter_map(|part| match part {
                    UserInput::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            let images = content.iter().filter_map(user_input_image).collect();
            (id.into(), ThreadMessageContent::User { text, images })
        }
        ThreadItemPayload::AgentMessage { id, text, .. } => {
            (id.into(), ThreadMessageContent::Assistant { text })
        }
        ThreadItemPayload::CommandExecution {
            id,
            command,
            aggregated_output,
            exit_code,
            status,
            ..
        } => (
            id.into(),
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(command_status(status)),
                kind: AgentActivityKind::CommandExecution {
                    display_command: display_command(&command),
                    command,
                    output: aggregated_output.filter(|output| !output.is_empty()),
                    exit_code: exit_code.and_then(|code| i32::try_from(code).ok()),
                },
            }),
        ),
        ThreadItemPayload::FileChange {
            id,
            changes,
            status,
        } => {
            let id = TranscriptMessageId::from(id);
            return file_change_activities(&id, changes, status)
                .into_iter()
                .map(|(id, activity)| ThreadMessage {
                    id,
                    content: ThreadMessageContent::Activity(activity),
                })
                .collect();
        }
        ThreadItemPayload::McpToolCall {
            id,
            server,
            tool,
            arguments,
            result,
            error,
            status,
            ..
        } => {
            let output = result
                .map(|result| mcp_output(result.content))
                .filter(|output| !output.is_empty())
                .or_else(|| error.map(|error| error.message));
            (
                id.into(),
                ThreadMessageContent::Activity(AgentActivity {
                    status: Some(mcp_status(status)),
                    kind: AgentActivityKind::McpCall {
                        server,
                        tool,
                        input: arguments,
                        output,
                    },
                }),
            )
        }
        _ => return Vec::new(),
    };

    vec![ThreadMessage { id, content }]
}

pub(super) fn normalize_history_item(item: ThreadItem) -> Vec<ThreadMessage> {
    normalize_item(item)
        .into_iter()
        .filter(|message| !message_is_empty(message))
        .collect()
}

fn message_is_empty(message: &ThreadMessage) -> bool {
    match &message.content {
        ThreadMessageContent::User { text, images } => text.is_empty() && images.is_empty(),
        ThreadMessageContent::Assistant { text } => text.is_empty(),
        ThreadMessageContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution {
                command, output, ..
            } => command.is_empty() && output.as_deref().unwrap_or_default().is_empty(),
            AgentActivityKind::FileChange { .. } => false,
            AgentActivityKind::ToolCall { input, output, .. }
            | AgentActivityKind::McpCall { input, output, .. } => {
                input.is_null() && output.as_deref().unwrap_or_default().is_empty()
            }
        },
    }
}

fn user_input_image(input: &UserInput) -> Option<PromptImage> {
    let (mime_type, data) = match input {
        UserInput::Image {
            image: UserInputImageReference::Inline { url },
            ..
        } => {
            let (metadata, encoded) = url.strip_prefix("data:")?.split_once(",")?;
            if !metadata.ends_with(";base64") {
                return None;
            }
            let mime_type = metadata.strip_suffix(";base64")?;
            (mime_type, BASE64_STANDARD.decode(encoded).ok()?)
        }
        UserInput::LocalImage { path, .. } => {
            let mime_type = mime_type_for_path(path)?;
            (mime_type, std::fs::read(path).ok()?)
        }
        _ => return None,
    };
    Some(PromptImage {
        mime_type: mime_type.to_owned(),
        data: data.into(),
    })
}

fn mime_type_for_path(path: &str) -> Option<&'static str> {
    match std::path::Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}
