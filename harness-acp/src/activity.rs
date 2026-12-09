use std::path::Path;

use agent_client_protocol::v1::schema::{
    ContentBlock, Diff, EmbeddedResourceResource, PermissionOption, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, ToolCall, ToolCallContent, ToolCallStatus, ToolKind,
};
use serde_json::Value;
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, FileChange, FileChangeKind,
    TranscriptMessageId,
};

/// Maps an ACP `ToolCallStatus` into `t2code`'s `ActivityStatus`.
pub(crate) fn tool_status(status: ToolCallStatus) -> ActivityStatus {
    match status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => ActivityStatus::Running,
        ToolCallStatus::Completed => ActivityStatus::Completed,
        ToolCallStatus::Failed => ActivityStatus::Failed,
        _ => ActivityStatus::Running,
    }
}

/// Converts a resolved ACP `ToolCall` into one or more `t2code` activities.
pub(crate) fn tool_call_activities(
    tool_call: &ToolCall,
) -> Vec<(TranscriptMessageId, AgentActivity)> {
    let status = Some(tool_status(tool_call.status));

    let diffs = tool_call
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
            .map(|diff| {
                let path = diff.path.display().to_string();
                let id = format!("{}:file:{path}", tool_call.tool_call_id).into();
                let kind = if diff.old_text.is_none() {
                    FileChangeKind::Added
                } else if tool_call.kind == ToolKind::Delete {
                    FileChangeKind::Deleted
                } else {
                    FileChangeKind::Modified
                };
                let change = FileChange {
                    path,
                    kind,
                    diff: format_diff(diff),
                };
                (
                    id,
                    AgentActivity {
                        status,
                        kind: AgentActivityKind::FileChange { change },
                    },
                )
            })
            .collect();
    }

    let output = extract_output(tool_call);

    if tool_call.kind == ToolKind::Execute {
        let command = extract_command(tool_call);
        return vec![(
            tool_call.tool_call_id.to_string().into(),
            AgentActivity {
                status,
                kind: AgentActivityKind::CommandExecution {
                    display_command: display_command(&command),
                    command,
                    output,
                    exit_code: extract_exit_code(tool_call.raw_output.as_ref()),
                },
            },
        )];
    }

    let input = tool_call.raw_input.clone().unwrap_or(Value::Null);
    if let Some((server, tool)) = tool_call.name.as_deref().and_then(parse_mcp_tool_name) {
        return vec![(
            tool_call.tool_call_id.to_string().into(),
            AgentActivity {
                status,
                kind: AgentActivityKind::McpCall {
                    server,
                    tool,
                    input,
                    output,
                },
            },
        )];
    }

    let name = tool_call
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if tool_call.title.trim().is_empty() {
                "Tool".to_owned()
            } else {
                tool_call.title.clone()
            }
        });

    vec![(
        tool_call.tool_call_id.to_string().into(),
        AgentActivity {
            status,
            kind: AgentActivityKind::ToolCall {
                name,
                input,
                output,
            },
        },
    )]
}

/// Formats a human-readable approval prompt for an ACP permission request.
pub(crate) fn approval_description(
    request: &RequestPermissionRequest,
    known_tool_call: Option<&ToolCall>,
) -> String {
    let mut merged = known_tool_call.cloned().unwrap_or_else(|| {
        let title = request
            .tool_call
            .fields
            .title
            .clone()
            .or_else(|| request.tool_call.fields.name.clone())
            .unwrap_or_else(|| "Approve agent action".to_owned());
        ToolCall::new(request.tool_call.tool_call_id.clone(), title)
    });
    merged.update(request.tool_call.fields.clone());

    let mut description = if merged.kind == ToolKind::Execute {
        let command = extract_command(&merged);
        if command.is_empty() {
            "Run the displayed command".to_owned()
        } else {
            let display = display_command(&command);
            format!("$ {}", display.as_deref().unwrap_or(&command))
        }
    } else if !merged.title.trim().is_empty() {
        merged.title.clone()
    } else if let Some(name) = merged
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        name.to_owned()
    } else {
        "Approve agent action".to_owned()
    };

    let paths = merged
        .locations
        .iter()
        .map(|location| location.path.display().to_string())
        .chain(merged.content.iter().filter_map(|content| match content {
            ToolCallContent::Diff(diff) => Some(diff.path.display().to_string()),
            _ => None,
        }))
        .fold(Vec::new(), |mut acc, path| {
            if !acc.contains(&path) && !description.contains(&path) {
                acc.push(path);
            }
            acc
        });

    if !paths.is_empty() {
        description.push_str("\n\n");
        description.push_str(&paths.join("\n"));
    }

    description
}

/// Maps a binary allow/deny decision to an ACP permission response.
pub(crate) fn permission_response(
    options: &[PermissionOption],
    decision: ApprovalDecision,
) -> RequestPermissionResponse {
    let preferred = match decision {
        ApprovalDecision::Allow => [
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ],
        ApprovalDecision::Deny => [
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    };

    let selected = preferred.into_iter().find_map(|kind| {
        options
            .iter()
            .find(|option| option.kind == kind)
            .map(|option| option.option_id.clone())
    });

    match selected {
        Some(option_id) => RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option_id),
        )),
        None => RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled),
    }
}

/// Extracts the inner script from common POSIX shell wrappers for compact display.
pub(crate) fn display_command(command: &str) -> Option<String> {
    let args = shlex::split(command)?;
    let [shell, flag, script] = args.as_slice() else {
        return None;
    };
    let shell = Path::new(shell).file_name()?.to_str()?;
    if matches!(shell, "zsh" | "bash" | "sh") && matches!(flag.as_str(), "-lc" | "-c") {
        Some(script.clone())
    } else {
        None
    }
}

fn extract_command(tool_call: &ToolCall) -> String {
    if let Some(input) = &tool_call.raw_input {
        for key in ["command", "cmd"] {
            if let Some(value) = input.get(key) {
                if let Some(command) = value.as_str().filter(|cmd| !cmd.trim().is_empty()) {
                    return command.to_owned();
                }
                if let Some(parts) = value.as_array() {
                    let strings = parts.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                    if strings.len() == parts.len() && !strings.is_empty() {
                        if let Ok(joined) = shlex::try_join(strings.iter().copied()) {
                            return joined;
                        }
                        return strings.join(" ");
                    }
                }
            }
        }
    }
    tool_call.title.clone()
}

fn extract_output(tool_call: &ToolCall) -> Option<String> {
    let content_text = tool_call
        .content
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::Content(item) => content_block_text(&item.content),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !content_text.is_empty() {
        return Some(content_text);
    }

    let raw = tool_call.raw_output.as_ref()?;
    format_raw_output(raw).filter(|text| !text.is_empty())
}

fn format_raw_output(raw: &Value) -> Option<String> {
    match raw {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => {
            for key in ["aggregated_output", "output", "text"] {
                if let Some(text) = map.get(key).and_then(Value::as_str)
                    && !text.is_empty()
                {
                    return Some(text.to_owned());
                }
            }
            let stdout = map
                .get("stdout")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let stderr = map
                .get("stderr")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            match (stdout, stderr) {
                (Some(out), Some(err)) => Some(format!("{out}\n{err}")),
                (Some(out), None) => Some(out.to_owned()),
                (None, Some(err)) => Some(err.to_owned()),
                (None, None) => {
                    if let Some(message) = map
                        .get("error")
                        .and_then(|err| err.as_str().or_else(|| err.get("message")?.as_str()))
                    {
                        return Some(message.to_owned());
                    }
                    Some(raw.to_string())
                }
            }
        }
        other => Some(other.to_string()),
    }
}

fn extract_exit_code(raw_output: Option<&Value>) -> Option<i32> {
    let map = raw_output?.as_object()?;
    for key in ["exit_code", "exitCode"] {
        if let Some(code) = map.get(key).and_then(Value::as_i64)
            && let Ok(code) = i32::try_from(code)
        {
            return Some(code);
        }
    }
    None
}

fn content_block_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::ResourceLink(link) => Some(link.uri.clone()),
        ContentBlock::Resource(embedded) => match &embedded.resource {
            EmbeddedResourceResource::TextResourceContents(text) => Some(text.text.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn parse_mcp_tool_name(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

fn format_diff(diff: &Diff) -> String {
    let Some(old_text) = diff.old_text.as_deref() else {
        return diff
            .new_text
            .lines()
            .map(|line| format!("+{line}"))
            .collect::<Vec<_>>()
            .join("\n");
    };

    if old_text == diff.new_text {
        return String::new();
    }

    let old_lines = old_text.lines().collect::<Vec<_>>();
    let new_lines = diff.new_text.lines().collect::<Vec<_>>();

    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();

    let old_end = old_lines.len() - suffix;
    let new_end = new_lines.len() - suffix;

    let mut lines = Vec::new();
    for line in &old_lines[prefix..old_end] {
        lines.push(format!("-{line}"));
    }
    for line in &new_lines[prefix..new_end] {
        lines.push(format!("+{line}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        PermissionOptionId, ToolCallLocation, ToolCallUpdate, ToolCallUpdateFields,
    };
    use serde_json::json;

    #[test]
    fn maps_execute_tool_call_with_shell_wrapper_and_exit_code() {
        let tool_call = ToolCall::new("call-1", "Run tests")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"command": "/bin/zsh -lc 'cargo test --all'"}))
            .raw_output(json!({"stdout": "ok", "exit_code": 0}));

        let activities = tool_call_activities(&tool_call);
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].0.as_str(), "call-1");
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "/bin/zsh -lc 'cargo test --all'".to_owned(),
                    display_command: Some("cargo test --all".to_owned()),
                    output: Some("ok".to_owned()),
                    exit_code: Some(0),
                },
            }
        );
    }

    #[test]
    fn maps_diff_tool_calls_to_file_change_activities() {
        let tool_call = ToolCall::new("edit-1", "Edit files")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Completed)
            .content(vec![
                ToolCallContent::Diff(Diff::new("src/new.rs", "fn main() {}\n")),
                ToolCallContent::Diff(
                    Diff::new("src/lib.rs", "line 1\nnew line\nline 3\n")
                        .old_text("line 1\nold line\nline 3\n"),
                ),
            ]);

        let activities = tool_call_activities(&tool_call);
        assert_eq!(activities.len(), 2);
        assert_eq!(activities[0].0.as_str(), "edit-1:file:src/new.rs");
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    change: FileChange {
                        path: "src/new.rs".to_owned(),
                        kind: FileChangeKind::Added,
                        diff: "+fn main() {}".to_owned(),
                    },
                },
            }
        );
        assert_eq!(activities[1].0.as_str(), "edit-1:file:src/lib.rs");
        assert_eq!(
            activities[1].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    change: FileChange {
                        path: "src/lib.rs".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: "-old line\n+new line".to_owned(),
                    },
                },
            }
        );
    }

    #[test]
    fn maps_mcp_and_generic_tool_calls() {
        let mcp = ToolCall::new("mcp-1", "Search docs")
            .name("mcp__docs__search")
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"query": "acp"}))
            .raw_output(json!("found"));
        assert_eq!(
            tool_call_activities(&mcp)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::McpCall {
                    server: "docs".to_owned(),
                    tool: "search".to_owned(),
                    input: json!({"query": "acp"}),
                    output: Some("found".to_owned()),
                },
            }
        );

        let generic = ToolCall::new("read-1", "Read Cargo.toml")
            .name("read_file")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::InProgress)
            .raw_input(json!({"path": "Cargo.toml"}));
        assert_eq!(
            tool_call_activities(&generic)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Running),
                kind: AgentActivityKind::ToolCall {
                    name: "read_file".to_owned(),
                    input: json!({"path": "Cargo.toml"}),
                    output: None,
                },
            }
        );
    }

    #[test]
    fn selects_expected_permission_option_for_allow_and_deny() {
        let options = vec![
            PermissionOption::new(
                "allow-always",
                "Always allow",
                PermissionOptionKind::AllowAlways,
            ),
            PermissionOption::new("allow-once", "Allow once", PermissionOptionKind::AllowOnce),
            PermissionOption::new(
                "reject-always",
                "Always deny",
                PermissionOptionKind::RejectAlways,
            ),
            PermissionOption::new("reject-once", "Deny once", PermissionOptionKind::RejectOnce),
        ];

        assert_eq!(
            permission_response(&options, ApprovalDecision::Allow).outcome,
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                PermissionOptionId::new("allow-once")
            ))
        );
        assert_eq!(
            permission_response(&options, ApprovalDecision::Deny).outcome,
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                PermissionOptionId::new("reject-once")
            ))
        );
        assert_eq!(
            permission_response(&[], ApprovalDecision::Deny).outcome,
            RequestPermissionOutcome::Cancelled
        );
    }

    #[test]
    fn formats_approval_descriptions_for_commands_and_files() {
        let cmd_request = RequestPermissionRequest::new(
            "sess-1",
            ToolCallUpdate::new(
                "call-1",
                ToolCallUpdateFields::new()
                    .kind(ToolKind::Execute)
                    .raw_input(json!({"command": "/bin/zsh -lc 'cargo test'"})),
            ),
            Vec::new(),
        );
        assert_eq!(approval_description(&cmd_request, None), "$ cargo test");

        let edit_request = RequestPermissionRequest::new(
            "sess-1",
            ToolCallUpdate::new(
                "call-2",
                ToolCallUpdateFields::new()
                    .title("Modify configuration")
                    .locations(vec![ToolCallLocation::new("Cargo.toml")]),
            ),
            Vec::new(),
        );
        assert_eq!(
            approval_description(&edit_request, None),
            "Modify configuration\n\nCargo.toml"
        );
    }
}
