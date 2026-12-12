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

/// Extra terminal output/exit metadata accumulated from ACP `_meta` fields.
#[derive(Default, Debug, Clone)]
pub(crate) struct ToolCallTerminalMeta {
    pub(crate) output: String,
    pub(crate) exit_code: Option<i32>,
}

impl ToolCallTerminalMeta {
    pub(crate) fn merge_meta(&mut self, meta: Option<&agent_client_protocol::v1::schema::Meta>) {
        let Some(meta) = meta else {
            return;
        };

        if let Some(delta) = meta
            .get("terminal_output_delta")
            .and_then(|value| value.get("data").or(Some(value)))
            .and_then(Value::as_str)
        {
            self.output.push_str(delta);
        } else if let Some(snapshot) = meta
            .get("terminal_output")
            .and_then(|value| value.get("data").or(Some(value)))
            .and_then(Value::as_str)
        {
            self.output.clear();
            self.output.push_str(snapshot);
        }

        if let Some(exit) = meta.get("terminal_exit").and_then(Value::as_object) {
            for key in ["exit_code", "exitCode"] {
                if let Some(code) = exit.get(key).and_then(Value::as_i64)
                    && let Ok(code) = i32::try_from(code)
                {
                    self.exit_code = Some(code);
                    break;
                }
            }
        }
    }
}

/// Converts a resolved ACP `ToolCall` into one or more `t2code` activities.
pub(crate) fn tool_call_activities(
    tool_call: &ToolCall,
    terminal_meta: &ToolCallTerminalMeta,
) -> Vec<(TranscriptMessageId, AgentActivity)> {
    let status = Some(tool_status(tool_call.status));

    // Handle diffs first (FileChange)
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
                let kind = diff_change_kind(diff, tool_call.kind);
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

    let output = extract_output(tool_call, terminal_meta);
    let input = tool_call.raw_input.clone().unwrap_or(Value::Null);
    let title = (!tool_call.title.trim().is_empty()).then(|| tool_call.title.clone());
    let tool_name = tool_call
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);

    // Check for MCP tools first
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

    // Match on ToolKind to determine activity type
    match tool_call.kind {
        ToolKind::Execute => {
            let command = extract_command(tool_call);
            vec![(
                tool_call.tool_call_id.to_string().into(),
                AgentActivity {
                    status,
                    kind: AgentActivityKind::CommandExecution {
                        display_command: display_command(&command),
                        command,
                        output,
                        exit_code: extract_exit_code(
                            tool_call.raw_output.as_ref(),
                            terminal_meta.exit_code,
                        ),
                    },
                },
            )]
        }
        ToolKind::Read => {
            // Check tool name for specific read operations
            if let Some(tool_name_str) = tool_call.name.as_deref() {
                let tool_name_lower = tool_name_str.to_lowercase();

                // ListDirectory operation
                if (tool_name_lower.contains("list") || tool_name_lower.contains("ls"))
                    && (tool_name_lower.contains("dir") || tool_name_lower.contains("directory"))
                {
                    if let Some(path) = extract_file_path(&input) {
                        return vec![(
                            tool_call.tool_call_id.to_string().into(),
                            AgentActivity {
                                status,
                                kind: AgentActivityKind::ListDirectory {
                                    path,
                                    entries: output,
                                },
                            },
                        )];
                    }
                }
            }

            // Try to extract path for file reads
            if let Some(path) = extract_file_path(&input) {
                vec![(
                    tool_call.tool_call_id.to_string().into(),
                    AgentActivity {
                        status,
                        kind: AgentActivityKind::ReadFile { path, content: output },
                    },
                )]
            } else {
                // Generic read operation
                let name = title
                    .or_else(|| tool_name.clone())
                    .unwrap_or_else(|| "Read".to_owned());
                vec![(
                    tool_call.tool_call_id.to_string().into(),
                    AgentActivity {
                        status,
                        kind: AgentActivityKind::Read { name, input, output },
                    },
                )]
            }
        }
        ToolKind::Edit => {
            // Try to extract path for file writes
            if let Some(path) = extract_file_path(&input) {
                vec![(
                    tool_call.tool_call_id.to_string().into(),
                    AgentActivity {
                        status,
                        kind: AgentActivityKind::WriteFile { path, content: output },
                    },
                )]
            } else {
                // Generic edit operation
                let name = tool_name
                    .or(title)
                    .unwrap_or_else(|| "Edit".to_owned());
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
        }
        ToolKind::Delete => {
            let name = tool_name
                .or(title)
                .unwrap_or_else(|| "Delete".to_owned());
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
        ToolKind::Move => {
            let name = tool_name
                .or(title)
                .unwrap_or_else(|| "Move".to_owned());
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
        ToolKind::Search => {
            let name = tool_name
                .or(title)
                .unwrap_or_else(|| "Search".to_owned());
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
        ToolKind::Think => {
            let name = tool_name
                .or(title)
                .unwrap_or_else(|| "Think".to_owned());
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
        ToolKind::Fetch => {
            let name = tool_name
                .or(title)
                .unwrap_or_else(|| "Fetch".to_owned());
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
        ToolKind::SwitchMode => {
            let name = tool_name
                .or(title)
                .unwrap_or_else(|| "Switch Mode".to_owned());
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
        ToolKind::Other => {
            let name = if input.is_null() {
                title.or(tool_name)
            } else {
                tool_name.or(title)
            }
            .unwrap_or_else(|| "Tool".to_owned());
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
        _ => {
            // Fallback for future ToolKind variants
            let name = if input.is_null() {
                title.or(tool_name)
            } else {
                tool_name.or(title)
            }
            .unwrap_or_else(|| "Tool".to_owned());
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
    }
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

fn diff_change_kind(diff: &Diff, tool_kind: ToolKind) -> FileChangeKind {
    if let Some(kind) = diff
        .meta
        .as_ref()
        .and_then(|meta| meta.get("kind"))
        .and_then(Value::as_str)
    {
        match kind.to_ascii_lowercase().as_str() {
            "add" | "added" | "create" | "created" => return FileChangeKind::Added,
            "delete" | "deleted" | "remove" | "removed" => return FileChangeKind::Deleted,
            "update" | "updated" | "modify" | "modified" => return FileChangeKind::Modified,
            _ => {}
        }
    }

    if diff.old_text.is_none() {
        FileChangeKind::Added
    } else if tool_kind == ToolKind::Delete {
        FileChangeKind::Deleted
    } else {
        FileChangeKind::Modified
    }
}

fn extract_output(tool_call: &ToolCall, terminal_meta: &ToolCallTerminalMeta) -> Option<String> {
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

    if !terminal_meta.output.is_empty() {
        return Some(terminal_meta.output.clone());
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
                    if map.is_empty()
                        || map.keys().all(|key| {
                            matches!(key.as_str(), "exit_code" | "exitCode" | "signal" | "status")
                        })
                    {
                        return None;
                    }
                    Some(raw.to_string())
                }
            }
        }
        other => Some(other.to_string()),
    }
}

fn extract_exit_code(raw_output: Option<&Value>, terminal_exit_code: Option<i32>) -> Option<i32> {
    if let Some(map) = raw_output.and_then(Value::as_object) {
        for key in ["exit_code", "exitCode"] {
            if let Some(code) = map.get(key).and_then(Value::as_i64)
                && let Ok(code) = i32::try_from(code)
            {
                return Some(code);
            }
        }
    }
    terminal_exit_code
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

fn extract_file_path(input: &Value) -> Option<String> {
    if let Some(path) = input.get("path").and_then(Value::as_str) {
        if !path.is_empty() {
            return Some(path.to_owned());
        }
    }
    if let Some(path) = input.get("file_path").and_then(Value::as_str) {
        if !path.is_empty() {
            return Some(path.to_owned());
        }
    }
    if let Some(path) = input.get("filepath").and_then(Value::as_str) {
        if !path.is_empty() {
            return Some(path.to_owned());
        }
    }
    None
}

fn format_diff(diff: &Diff) -> String {
    let old_text = diff.old_text.as_deref().unwrap_or("");
    if diff.old_text.is_some() && old_text == diff.new_text {
        return String::new();
    }

    similar::TextDiff::from_lines(old_text, &diff.new_text)
        .iter_all_changes()
        .filter_map(|change| {
            let sign = match change.tag() {
                similar::ChangeTag::Delete => '-',
                similar::ChangeTag::Insert => '+',
                similar::ChangeTag::Equal => return None,
            };
            let line = change.value().trim_end_matches(['\r', '\n']);
            Some(format!("{sign}{line}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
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

        let activities = tool_call_activities(&tool_call, &ToolCallTerminalMeta::default());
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
    fn maps_terminal_meta_deltas_and_exit_code_and_ignores_metadata_only_raw_output() {
        let mut terminal_meta = ToolCallTerminalMeta::default();
        let meta1: agent_client_protocol::v1::schema::Meta = serde_json::from_value(json!({
            "terminal_output_delta": {"data": "hello ", "terminal_id": "exec-1"}
        }))
        .unwrap();
        let meta2: agent_client_protocol::v1::schema::Meta = serde_json::from_value(json!({
            "terminal_output_delta": {"data": "world\n", "terminal_id": "exec-1"},
            "terminal_exit": {"exit_code": 2, "signal": null, "terminal_id": "exec-1"}
        }))
        .unwrap();
        terminal_meta.merge_meta(Some(&meta1));
        terminal_meta.merge_meta(Some(&meta2));

        let tool_call = ToolCall::new("exec-1", "echo hello world")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Failed)
            .raw_input(json!({"command": "echo hello world"}));

        let activities = tool_call_activities(&tool_call, &terminal_meta);
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Failed),
                kind: AgentActivityKind::CommandExecution {
                    command: "echo hello world".to_owned(),
                    display_command: None,
                    output: Some("hello world\n".to_owned()),
                    exit_code: Some(2),
                },
            }
        );

        let silent_cmd = ToolCall::new("exec-2", "true")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"command": "true"}))
            .raw_output(json!({"exit_code": 0}));
        let silent = tool_call_activities(&silent_cmd, &ToolCallTerminalMeta::default());
        assert_eq!(
            silent[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "true".to_owned(),
                    display_command: None,
                    output: None,
                    exit_code: Some(0),
                },
            }
        );
    }

    #[test]
    fn maps_diff_tool_calls_to_file_change_activities() {
        let deleted_meta: agent_client_protocol::v1::schema::Meta =
            serde_json::from_value(json!({"kind": "delete"})).unwrap();
        let tool_call = ToolCall::new("edit-1", "Edit files")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Completed)
            .content(vec![
                ToolCallContent::Diff(Diff::new("src/new.rs", "fn main() {}\n")),
                ToolCallContent::Diff(
                    Diff::new("src/lib.rs", "line 1\nnew line\nline 3\n")
                        .old_text("line 1\nold line\nline 3\n"),
                ),
                ToolCallContent::Diff(
                    Diff::new("src/old.rs", "")
                        .old_text("gone\n")
                        .meta(deleted_meta),
                ),
            ]);

        let activities = tool_call_activities(&tool_call, &ToolCallTerminalMeta::default());
        assert_eq!(activities.len(), 3);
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
        assert_eq!(activities[2].0.as_str(), "edit-1:file:src/old.rs");
        assert_eq!(
            activities[2].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    change: FileChange {
                        path: "src/old.rs".to_owned(),
                        kind: FileChangeKind::Deleted,
                        diff: "-gone".to_owned(),
                    },
                },
            }
        );
    }

    #[test]
    fn formats_multi_hunk_diff_without_unchanged_middle_lines() {
        let diff = Diff::new("src/lib.rs", "a\nB\nc\nd\nE\nf\n").old_text("a\nb\nc\nd\ne\nf\n");
        assert_eq!(format_diff(&diff), "-b\n+B\n-e\n+E");
    }

    #[test]
    fn maps_mcp_and_generic_tool_calls() {
        let empty_meta = ToolCallTerminalMeta::default();
        let mcp = ToolCall::new("mcp-1", "Search docs")
            .name("mcp__docs__search")
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"query": "acp"}))
            .raw_output(json!("found"));
        assert_eq!(
            tool_call_activities(&mcp, &empty_meta)[0].1,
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
            tool_call_activities(&generic, &empty_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Running),
                kind: AgentActivityKind::ReadFile {
                    path: "Cargo.toml".to_owned(),
                    content: None,
                },
            }
        );

        let title_only_read = ToolCall::new("read-2", "Read file '/tmp/note.txt'")
            .name("exec_command")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Completed)
            .raw_output(json!({"exit_code": 0}));
        let mut read_meta = ToolCallTerminalMeta::default();
        read_meta.output.push_str("alpha\nbeta\n");
        assert_eq!(
            tool_call_activities(&title_only_read, &read_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::Read {
                    name: "Read file '/tmp/note.txt'".to_owned(),
                    input: Value::Null,
                    output: Some("alpha\nbeta\n".to_owned()),
                },
            }
        );
    }

    #[test]
    fn maps_file_operation_tools() {
        let empty_meta = ToolCallTerminalMeta::default();

        let read_file = ToolCall::new("rf-1", "Read file")
            .name("read_file")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"path": "src/main.rs"}))
            .raw_output(json!("fn main() {}"));
        assert_eq!(
            tool_call_activities(&read_file, &empty_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::ReadFile {
                    path: "src/main.rs".to_owned(),
                    content: Some("fn main() {}".to_owned()),
                },
            }
        );

        let write_file = ToolCall::new("wf-1", "Write file")
            .name("write_file")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"file_path": "config.json"}))
            .raw_output(json!("written"));
        assert_eq!(
            tool_call_activities(&write_file, &empty_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::WriteFile {
                    path: "config.json".to_owned(),
                    content: Some("written".to_owned()),
                },
            }
        );

        let list_dir = ToolCall::new("ld-1", "List directory")
            .name("list_directory")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"path": "/tmp"}))
            .raw_output(json!("file1.txt\nfile2.txt"));
        assert_eq!(
            tool_call_activities(&list_dir, &empty_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::ListDirectory {
                    path: "/tmp".to_owned(),
                    entries: Some("file1.txt\nfile2.txt".to_owned()),
                },
            }
        );
    }

    #[test]
    fn maps_read_tool_calls() {
        let empty_meta = ToolCallTerminalMeta::default();

        let read_tool = ToolCall::new("read-1", "Query database")
            .name("query")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"query": "SELECT * FROM users"}))
            .raw_output(json!("3 rows returned"));
        assert_eq!(
            tool_call_activities(&read_tool, &empty_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::Read {
                    name: "Query database".to_owned(),
                    input: json!({"query": "SELECT * FROM users"}),
                    output: Some("3 rows returned".to_owned()),
                },
            }
        );

        let read_no_title = ToolCall::new("read-2", "")
            .name("get_config")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Completed)
            .raw_input(json!({"key": "timeout"}))
            .raw_output(json!("30s"));
        assert_eq!(
            tool_call_activities(&read_no_title, &empty_meta)[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::Read {
                    name: "get_config".to_owned(),
                    input: json!({"key": "timeout"}),
                    output: Some("30s".to_owned()),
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
