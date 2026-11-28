use codex_codes::{Notification, ServerRequest, ThreadItem, ThreadItemPayload};

use crate::harness::RunEvent;

#[derive(Clone, Copy)]
pub(super) enum ApprovalKind {
    Command,
    FileChange,
}

pub(super) fn normalize_notification(notification: Notification) -> Option<RunEvent> {
    match notification {
        Notification::TurnStarted(_) => Some(RunEvent::Status("Codex is working".to_owned())),
        Notification::AgentMessageDelta(delta) => Some(RunEvent::AssistantTextDelta {
            item_id: delta.item_id,
            delta: delta.delta,
        }),
        Notification::ItemStarted(event) => normalize_item(event.item, false),
        Notification::ItemCompleted(event) => normalize_item(event.item, true),
        Notification::Error(error) => Some(RunEvent::Diagnostic(error.error.message)),
        _ => None,
    }
}

pub(super) fn belongs_to_turn(notification: &Notification, turn_id: &str) -> bool {
    let notification_turn_id = match notification {
        Notification::TurnStarted(event) => Some(event.turn.id.as_str()),
        Notification::AgentMessageDelta(event) => Some(event.turn_id.as_str()),
        Notification::ItemStarted(event) => Some(event.turn_id.as_str()),
        Notification::ItemCompleted(event) => Some(event.turn_id.as_str()),
        _ => None,
    };
    notification_turn_id.is_none_or(|notification_turn_id| notification_turn_id == turn_id)
}

fn normalize_item(item: ThreadItem, completed: bool) -> Option<RunEvent> {
    match item.payload {
        ThreadItemPayload::AgentMessage { id, text, .. } if completed => {
            Some(RunEvent::AssistantMessage { item_id: id, text })
        }
        ThreadItemPayload::CommandExecution {
            id,
            command,
            aggregated_output,
            exit_code,
            ..
        } => Some(RunEvent::ToolActivity {
            item_id: id,
            tool_name: "shell".to_owned(),
            input: command,
            output: format_tool_output(aggregated_output, exit_code),
            completed,
        }),
        ThreadItemPayload::FileChange { id, changes, .. } => {
            let paths = changes
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Some(RunEvent::ToolActivity {
                item_id: id,
                tool_name: "File change".to_owned(),
                input: paths,
                output: None,
                completed,
            })
        }
        ThreadItemPayload::McpToolCall {
            id,
            server,
            tool,
            arguments,
            result,
            error,
            ..
        } => Some(RunEvent::ToolActivity {
            item_id: id,
            tool_name: format!("{server}.{tool}"),
            input: arguments.to_string(),
            output: result
                .map(|result| format_mcp_output(result.content))
                .filter(|output| !output.is_empty())
                .or_else(|| error.map(|error| error.message)),
            completed,
        }),
        _ => None,
    }
}

fn format_tool_output(output: Option<String>, exit_code: Option<i64>) -> Option<String> {
    let mut output = output
        .filter(|output| !output.is_empty())
        .unwrap_or_default();
    if let Some(code) = exit_code.filter(|code| *code != 0) {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!("Exit code: {code}"));
    }
    (!output.is_empty()).then_some(output)
}

fn format_mcp_output(content: Vec<serde_json::Value>) -> String {
    content
        .into_iter()
        .map(|item| {
            item.get("text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| item.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn normalize_approval(request: &ServerRequest) -> Option<(ApprovalKind, String)> {
    let (kind, action, reason, root) = match request {
        ServerRequest::CmdExecApproval(params) => (
            ApprovalKind::Command,
            params
                .command
                .as_deref()
                .unwrap_or("Run the displayed command"),
            params.reason.as_deref(),
            None,
        ),
        ServerRequest::FileChangeApproval(params) => (
            ApprovalKind::FileChange,
            "Apply the displayed file changes",
            params.reason.as_deref(),
            params.grant_root.as_deref(),
        ),
        _ => return None,
    };
    let mut description = action.to_owned();
    if let Some(reason) = reason {
        description.push('\n');
        description.push_str(reason);
    }
    if let Some(root) = root {
        description.push_str(&format!("\nRequested write access: {root}"));
    }
    Some((kind, description))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_codes::{CommandExecutionStatus, ThreadItemPayload};
    use serde_json::json;

    fn notification(method: &str, params: serde_json::Value) -> Notification {
        Notification::from_envelope(method, Some(params)).unwrap()
    }

    #[test]
    fn normalizes_incremental_and_final_assistant_text_separately() {
        let delta = normalize_notification(notification(
            "item/agentMessage/delta",
            json!({"itemId": "1", "delta": "hello"}),
        ));
        assert!(
            matches!(delta, Some(RunEvent::AssistantTextDelta { item_id, delta })
            if item_id == "1" && delta == "hello")
        );

        let message = normalize_notification(notification(
            "item/completed",
            json!({"item": {"id": "1", "type": "agentMessage", "text": "hello!"}}),
        ));
        assert!(
            matches!(message, Some(RunEvent::AssistantMessage { item_id, text })
            if item_id == "1" && text == "hello!")
        );
    }

    #[test]
    fn preserves_the_command_and_reason_for_human_approval() {
        let request = ServerRequest::from_envelope(
            "item/commandExecution/requestApproval",
            Some(json!({
                "command": "cargo test", "reason": "Needs network access"
            })),
        )
        .unwrap();
        let (kind, description) = normalize_approval(&request).unwrap();
        assert!(matches!(kind, ApprovalKind::Command));
        assert!(description.contains("cargo test"));
        assert!(description.contains("Needs network access"));
    }

    #[test]
    fn keeps_command_input_separate_from_output() {
        let event = normalize_item(
            ThreadItem::from(ThreadItemPayload::CommandExecution {
                aggregated_output: Some("first\nsecond".to_owned()),
                command: "cargo test --all".to_owned(),
                command_actions: Vec::new(),
                cwd: serde_json::Value::Null,
                duration_ms: None,
                exit_code: Some(0),
                id: "tool-1".to_owned(),
                plugin_id: None,
                process_id: None,
                script_path: None,
                source: None,
                status: CommandExecutionStatus::Completed,
            }),
            true,
        )
        .unwrap();

        assert!(matches!(
            event,
            RunEvent::ToolActivity {
                tool_name,
                input,
                output: Some(output),
                completed: true,
                ..
            } if tool_name == "shell"
                && input == "cargo test --all"
                && output == "first\nsecond"
        ));
    }
}
