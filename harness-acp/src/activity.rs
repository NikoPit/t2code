use std::collections::HashMap;

use agent_client_protocol::v1::schema::{
    ContentBlock, Diff, ToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolKind,
};
use serde_json::Value;
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind,
};

pub(super) fn merge_update(
    calls: &mut HashMap<String, ToolCall>,
    update: ToolCallUpdate,
) -> ToolCall {
    let id = update.tool_call_id.to_string();
    let call = calls.entry(id).or_insert_with(|| {
        ToolCall::new(
            update.tool_call_id.clone(),
            update
                .fields
                .title
                .clone()
                .or_else(|| update.fields.name.clone())
                .unwrap_or_else(|| "Tool".to_owned()),
        )
    });
    call.update(update.fields);
    call.clone()
}

pub(super) fn from_tool_call(call: &ToolCall) -> Vec<(String, AgentActivity)> {
    let id = call.tool_call_id.to_string();
    let status = activity_status(call.status);
    let diffs = call
        .content
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::Diff(diff) => Some(diff),
            _ => None,
        })
        .collect::<Vec<_>>();

    if !diffs.is_empty() {
        return diffs
            .into_iter()
            .enumerate()
            .map(|(index, diff)| {
                let path = diff.path.display().to_string();
                let kind = if call.kind == ToolKind::Delete {
                    FileChangeKind::Deleted
                } else if diff.old_text.is_none() {
                    FileChangeKind::Added
                } else {
                    FileChangeKind::Modified
                };
                (
                    if index == 0 {
                        id.clone()
                    } else {
                        format!("{id}:file:{index}")
                    },
                    AgentActivity {
                        status,
                        kind: AgentActivityKind::FileChange {
                            change: FileChange {
                                path,
                                kind,
                                diff: unified_diff(diff),
                            },
                        },
                    },
                )
            })
            .collect();
    }

    let input = call.raw_input.clone().unwrap_or(Value::Null);
    let output = content_text(&call.content).or_else(|| call.raw_output.as_ref().map(json_text));
    let activity = if call.kind == ToolKind::Execute {
        let command = input
            .get("command")
            .and_then(command_text)
            .unwrap_or_else(|| call.title.clone());
        let exit_code = call
            .raw_output
            .as_ref()
            .and_then(|value| value.get("exitCode").or_else(|| value.get("exit_code")))
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok());
        AgentActivity {
            status,
            kind: AgentActivityKind::CommandExecution {
                command,
                display_command: None,
                output,
                exit_code,
            },
        }
    } else {
        AgentActivity {
            status,
            kind: AgentActivityKind::ToolCall {
                name: call.name.clone().unwrap_or_else(|| call.title.clone()),
                input,
                output,
            },
        }
    };
    vec![(id, activity)]
}

pub(super) fn content_text(content: &[ToolCallContent]) -> Option<String> {
    let text = content
        .iter()
        .filter_map(|item| match item {
            ToolCallContent::Content(content) => match &content.content {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

fn activity_status(status: ToolCallStatus) -> Option<ActivityStatus> {
    match status {
        ToolCallStatus::Pending => None,
        ToolCallStatus::InProgress => Some(ActivityStatus::Running),
        ToolCallStatus::Completed => Some(ActivityStatus::Completed),
        ToolCallStatus::Failed => Some(ActivityStatus::Failed),
        _ => None,
    }
}

fn json_text(value: &Value) -> String {
    for key in ["aggregated_output", "output", "stdout"] {
        if let Some(output) = value.get(key).and_then(Value::as_str) {
            return output.to_owned();
        }
    }
    value
        .as_str()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn command_text(value: &Value) -> Option<String> {
    match value {
        Value::String(command) => Some(command.clone()),
        Value::Array(args) => {
            let args = args.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?;
            shlex::try_join(args).ok()
        }
        _ => None,
    }
}

fn unified_diff(diff: &Diff) -> String {
    similar::TextDiff::from_lines(diff.old_text.as_deref().unwrap_or_default(), &diff.new_text)
        .unified_diff()
        .context_radius(3)
        .to_string()
}
