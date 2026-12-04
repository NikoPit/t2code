use codex_codes::{GeneratedImageRef, ThreadItem, ThreadItemPayload, UserInput};

use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ImageSource, ThreadMessage,
    ThreadMessageContent,
};

use super::activity::{
    command_status, display_command, file_change_activities, mcp_output, mcp_status,
};

/// Converts a Codex item to the shared message model used by history and live updates.
pub(super) fn normalize_item(item: ThreadItem) -> Vec<ThreadMessage> {
    let (id, content) = match item.payload {
        ThreadItemPayload::UserMessage { id, content, .. } => {
            let text = content
                .into_iter()
                .filter_map(|part| match part {
                    UserInput::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            (id, ThreadMessageContent::User { text })
        }
        ThreadItemPayload::AgentMessage { id, text, .. } => {
            (id, ThreadMessageContent::Assistant { text })
        }
        ThreadItemPayload::CommandExecution {
            id,
            command,
            aggregated_output,
            exit_code,
            status,
            ..
        } => (
            id,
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
                id,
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
        ThreadItemPayload::ImageGeneration {
            id,
            image,
            saved_path,
            status,
            ..
        } => {
            let source = if let Some(path) = saved_path {
                ImageSource::Path(path.0)
            } else {
                match image {
                    GeneratedImageRef::File { .. } => ImageSource::Unavailable,
                    GeneratedImageRef::Inline { result } => {
                        let data = result
                            .strip_prefix("data:")
                            .and_then(|data| data.split_once(',').map(|(_, data)| data))
                            .unwrap_or(&result);
                        ImageSource::Base64(data.to_owned())
                    }
                }
            };
            (
                id,
                ThreadMessageContent::Activity(AgentActivity {
                    status: Some(if status == "completed" {
                        ActivityStatus::Completed
                    } else {
                        ActivityStatus::Running
                    }),
                    kind: AgentActivityKind::Image { source },
                }),
            )
        }
        ThreadItemPayload::ImageView { id, path } => (
            id,
            ThreadMessageContent::Activity(AgentActivity {
                status: None,
                kind: AgentActivityKind::Image {
                    source: ImageSource::Path(path.0),
                },
            }),
        ),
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
        ThreadMessageContent::User { text } | ThreadMessageContent::Assistant { text } => {
            text.is_empty()
        }
        ThreadMessageContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution {
                command, output, ..
            } => command.is_empty() && output.as_deref().unwrap_or_default().is_empty(),
            AgentActivityKind::FileChange { .. } => false,
            AgentActivityKind::ToolCall { input, output, .. }
            | AgentActivityKind::McpCall { input, output, .. } => {
                input.is_null() && output.as_deref().unwrap_or_default().is_empty()
            }
            AgentActivityKind::Image { .. } => false,
        },
    }
}
