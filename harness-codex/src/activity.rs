//! Mapping of Codex thread items onto the activities the transcript renders.

use std::path::Path;

use serde_json::{Value, json};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind,
    TranscriptMessageId,
};

use crate::schema::{PatchChangeKind, ReasoningItem, ThreadItem};

/// Per-item state a streaming notification has changed since the item itself was reported.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ItemOverrides<'a> {
    /// Command output accumulated from `item/commandExecution/outputDelta`.
    pub(crate) output: Option<&'a str>,
}

/// Maps a `completed`/`inProgress`/`failed`/`declined` item status onto an activity status.
pub(crate) fn activity_status(status: Option<&str>) -> Option<ActivityStatus> {
    match status {
        Some("inProgress") => Some(ActivityStatus::Running),
        Some("completed") => Some(ActivityStatus::Completed),
        Some("failed") => Some(ActivityStatus::Failed),
        Some("declined") => Some(ActivityStatus::Denied),
        _ => None,
    }
}

/// Maps an item onto the activities it contributes to the transcript.
///
/// Items that carry a list of file changes produce one activity per file, with an id derived from
/// the item id, so a later update replaces exactly the files it reports.
pub(crate) fn item_activities(
    item: &ThreadItem,
    overrides: ItemOverrides<'_>,
) -> Vec<(TranscriptMessageId, AgentActivity)> {
    match item {
        ThreadItem::CommandExecution(command) => {
            let output = overrides
                .output
                .map(str::to_owned)
                .or_else(|| command.aggregated_output.clone())
                .filter(|output| !output.is_empty());
            activity(
                command.id.clone(),
                activity_status(command.status.as_deref()),
                AgentActivityKind::CommandExecution {
                    display_command: display_command(&command.command),
                    command: command.command.clone(),
                    output,
                    exit_code: command.exit_code,
                },
            )
        }
        ThreadItem::FileChange(change) => {
            let status = activity_status(change.status.as_deref());
            change
                .changes
                .iter()
                .map(|update| {
                    let id = format!("{}:file:{}", change.id, update.path);
                    let path = update.path.clone();
                    let kind = match &update.kind {
                        PatchChangeKind::Add => FileChangeKind::Added,
                        PatchChangeKind::Delete => FileChangeKind::Deleted,
                        PatchChangeKind::Update {
                            move_path: Some(to),
                        } => FileChangeKind::Renamed { to: to.clone() },
                        PatchChangeKind::Update { move_path: None } => FileChangeKind::Modified,
                        PatchChangeKind::Unknown => FileChangeKind::Modified,
                    };
                    (
                        TranscriptMessageId::from(id),
                        AgentActivity {
                            status,
                            kind: AgentActivityKind::FileChange {
                                change: FileChange {
                                    path,
                                    kind,
                                    diff: compact_diff(&update.diff),
                                },
                            },
                        },
                    )
                })
                .collect()
        }
        ThreadItem::McpToolCall(call) => {
            let output = call
                .result
                .as_ref()
                .and_then(mcp_result_text)
                .or_else(|| call.error.as_ref().map(|error| error.message.clone()))
                .filter(|output| !output.is_empty());
            activity(
                call.id.clone(),
                activity_status(call.status.as_deref()),
                AgentActivityKind::McpCall {
                    server: call.server.clone(),
                    tool: call.tool.clone(),
                    input: call.arguments.clone(),
                    output,
                },
            )
        }
        ThreadItem::WebSearch(search) => activity(
            search.id.clone(),
            Some(ActivityStatus::Completed),
            AgentActivityKind::Search {
                name: "webSearch".to_owned(),
                input: json!({ "query": search.query }),
                output: None,
            },
        ),
        ThreadItem::ImageView(view) => activity(
            view.id.clone(),
            Some(ActivityStatus::Completed),
            AgentActivityKind::Read {
                name: "imageView".to_owned(),
                input: json!({ "path": view.path }),
                output: None,
            },
        ),
        ThreadItem::FunctionCallOutput(output) => {
            let text = match &output.output {
                Value::String(text) => Some(text.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            };
            activity(
                output.id.clone(),
                Some(ActivityStatus::Completed),
                AgentActivityKind::ToolCall {
                    name: output.name.clone(),
                    input: Value::Null,
                    output: text,
                },
            )
        }
        ThreadItem::DynamicToolCall(call) => activity(
            call.id.clone(),
            activity_status(call.status.as_deref()),
            AgentActivityKind::ToolCall {
                name: call.tool.clone(),
                input: call.arguments.clone(),
                output: None,
            },
        ),
        ThreadItem::CollabAgentToolCall(call) => {
            let name = call
                .tool
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| call.tool.to_string());
            activity(
                call.id.clone(),
                activity_status(call.status.as_deref()),
                AgentActivityKind::ToolCall {
                    name,
                    input: json!({
                        "prompt": call.prompt,
                        "threads": call.receiver_thread_ids,
                    }),
                    output: None,
                },
            )
        }
        ThreadItem::ContextCompaction { id } => activity(
            id.clone(),
            Some(ActivityStatus::Completed),
            AgentActivityKind::ContextCompaction {
                summary: String::new(),
                error: None,
            },
        ),
        ThreadItem::UserMessage(_)
        | ThreadItem::AgentMessage(_)
        | ThreadItem::Reasoning(_)
        | ThreadItem::Plan { .. }
        | ThreadItem::Unknown { .. } => Vec::new(),
    }
}

fn activity(
    id: String,
    status: Option<ActivityStatus>,
    kind: AgentActivityKind,
) -> Vec<(TranscriptMessageId, AgentActivity)> {
    vec![(
        TranscriptMessageId::from(id),
        AgentActivity { status, kind },
    )]
}

/// Text to show for a completed reasoning item.
///
/// Codex streams a model-written summary and may also record raw reasoning content. The summary is
/// what the CLI shows, so it wins whenever the server recorded one.
pub(crate) fn reasoning_text(item: &ReasoningItem) -> String {
    let joined = |parts: &[String]| {
        parts
            .iter()
            .map(|part| part.trim())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let summary = joined(&item.summary);
    if summary.is_empty() {
        joined(&item.content)
    } else {
        summary
    }
}

fn mcp_result_text(result: &crate::schema::McpToolCallResult) -> Option<String> {
    let mut parts = Vec::new();
    for content in &result.content {
        match content.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = content.get("text").and_then(Value::as_str) {
                    parts.push(text.to_owned());
                }
            }
            _ => parts.push(content.to_string()),
        }
    }
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Reduces a unified diff to the changed lines, matching the diff shape other harnesses report.
///
/// Codex sends full hunks with context lines and `@@` headers for each changed file. The transcript
/// only shows what changed, so context and headers are dropped.
pub(crate) fn compact_diff(diff: &str) -> String {
    diff.lines()
        .filter_map(|line| {
            let sign = match line.chars().next() {
                Some('+') if !line.starts_with("+++") => '+',
                Some('-') if !line.starts_with("---") => '-',
                _ => return None,
            };
            Some(format!("{sign}{}", line[1..].trim_end()))
        })
        .collect::<Vec<_>>()
        .join("\n")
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> ThreadItem {
        ThreadItem::parse(&value).expect("item parses")
    }

    #[test]
    fn maps_command_execution_with_shell_wrapper_and_output() {
        let item = parse(json!({
            "type": "commandExecution",
            "id": "exec-1",
            "command": "/run/current-system/sw/bin/zsh -lc 'cat note.txt'",
            "status": "completed",
            "aggregatedOutput": "alpha\n",
            "exitCode": 0,
        }));

        assert_eq!(
            item_activities(&item, ItemOverrides::default()),
            vec![(
                "exec-1".into(),
                AgentActivity {
                    status: Some(ActivityStatus::Completed),
                    kind: AgentActivityKind::CommandExecution {
                        command: "/run/current-system/sw/bin/zsh -lc 'cat note.txt'".to_owned(),
                        display_command: Some("cat note.txt".to_owned()),
                        output: Some("alpha\n".to_owned()),
                        exit_code: Some(0),
                    },
                },
            )]
        );
    }

    #[test]
    fn streamed_output_replaces_the_reported_snapshot() {
        let item = parse(json!({
            "type": "commandExecution",
            "id": "exec-1",
            "command": "cargo test",
            "status": "inProgress",
        }));

        let activities = item_activities(
            &item,
            ItemOverrides {
                output: Some("running 1 test"),
            },
        );
        assert!(matches!(
            &activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Running),
                kind: AgentActivityKind::CommandExecution {
                    output: Some(output),
                    exit_code: None,
                    ..
                },
            } if output == "running 1 test"
        ));
    }

    #[test]
    fn maps_file_change_item_to_one_activity_per_file() {
        let item = parse(json!({
            "type": "fileChange",
            "id": "exec-8fde",
            "status": "completed",
            "changes": [
                {
                    "path": "/tmp/note.txt",
                    "kind": {"type": "update", "move_path": null},
                    "diff": "@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA2\n gamma\n",
                },
                {
                    "path": "/tmp/new.txt",
                    "kind": {"type": "add"},
                    "diff": "@@ -0,0 +1 @@\n+hello\n",
                },
                {
                    "path": "/tmp/old.txt",
                    "kind": {"type": "delete"},
                    "diff": "@@ -1 +0,0 @@\n-gone\n",
                },
                {
                    "path": "/tmp/a.txt",
                    "kind": {"type": "update", "move_path": "/tmp/b.txt"},
                    "diff": "",
                },
            ],
        }));

        let activities = item_activities(&item, ItemOverrides::default());
        assert_eq!(activities.len(), 4);
        assert_eq!(activities[0].0.as_str(), "exec-8fde:file:/tmp/note.txt");
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    change: FileChange {
                        path: "/tmp/note.txt".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: "-beta\n+BETA2".to_owned(),
                    },
                },
            }
        );
        assert!(matches!(
            &activities[1].1.kind,
            AgentActivityKind::FileChange { change }
                if change.kind == FileChangeKind::Added && change.diff == "+hello"
        ));
        assert!(matches!(
            &activities[2].1.kind,
            AgentActivityKind::FileChange { change }
                if change.kind == FileChangeKind::Deleted && change.diff == "-gone"
        ));
        assert!(matches!(
            &activities[3].1.kind,
            AgentActivityKind::FileChange { change }
                if matches!(&change.kind, FileChangeKind::Renamed { to } if to == "/tmp/b.txt")
        ));
    }

    #[test]
    fn declined_commands_report_denied() {
        let item = parse(json!({
            "type": "commandExecution",
            "id": "exec-1",
            "command": "rm -rf build",
            "status": "declined",
        }));
        assert_eq!(
            item_activities(&item, ItemOverrides::default())[0].1.status,
            Some(ActivityStatus::Denied)
        );
    }

    #[test]
    fn maps_mcp_and_search_items() {
        let call = parse(json!({
            "type": "mcpToolCall",
            "id": "mcp-1",
            "server": "docs",
            "tool": "search",
            "arguments": {"query": "acp"},
            "status": "completed",
            "result": {"content": [{"type": "text", "text": "found"}]},
        }));
        assert_eq!(
            item_activities(&call, ItemOverrides::default())[0].1,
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

        let search = parse(json!({
            "type": "webSearch",
            "id": "ws-1",
            "query": "codex app server",
        }));
        assert!(matches!(
            &item_activities(&search, ItemOverrides::default())[0].1.kind,
            AgentActivityKind::Search { name, .. } if name == "webSearch"
        ));
    }

    #[test]
    fn items_without_an_activity_kind_produce_nothing() {
        for value in [
            json!({"type": "plan", "id": "plan-1", "text": "- step one"}),
            json!({"type": "enteredReviewMode", "id": "rev-1", "review": ""}),
            json!({"type": "somethingNew", "id": "new-1"}),
        ] {
            let item = parse(value);
            assert!(item_activities(&item, ItemOverrides::default()).is_empty());
        }
    }

    #[test]
    fn reasoning_prefers_the_summary_over_raw_content() {
        let item = parse(json!({
            "type": "reasoning",
            "id": "rs-1",
            "summary": ["Look at ", "the diff."],
            "content": ["raw chain of thought"],
        }));
        let ThreadItem::Reasoning(reasoning) = &item else {
            panic!("expected a reasoning item");
        };
        assert_eq!(reasoning_text(reasoning), "Look at\n\nthe diff.");

        let content_only = parse(json!({
            "type": "reasoning",
            "id": "rs-2",
            "summary": [],
            "content": ["only content"],
        }));
        let ThreadItem::Reasoning(reasoning) = &content_only else {
            panic!("expected a reasoning item");
        };
        assert_eq!(reasoning_text(reasoning), "only content");
    }

    #[test]
    fn compact_diff_keeps_only_changed_lines() {
        assert_eq!(
            compact_diff("@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA2\n gamma\n"),
            "-beta\n+BETA2"
        );
        assert_eq!(compact_diff(""), "");
        assert_eq!(
            compact_diff("--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-x\n+y\n"),
            "-x\n+y"
        );
    }
}
