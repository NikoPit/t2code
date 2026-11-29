use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use codex_codes::{
    AsyncClient, SortDirection, Thread, ThreadItem, ThreadItemPayload, ThreadItemsListCursor,
    ThreadItemsListParams, ThreadItemsListResponse, ThreadListParams, ThreadListResponse,
    ThreadResumeParams, ThreadSortKey,
};
use tokio::time::timeout;

use t2code_harness::{
    AgentActivity, AgentActivityKind, HarnessThread, ThreadMessage, ThreadMessageContent,
};

use super::activity::{command_status, file_change_status, file_changes, mcp_output, mcp_status};
use super::session::{STARTUP_TIMEOUT, connect, thread_params};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const PAGE_SIZE: i64 = 100;

pub(super) async fn list(working_dir: &Path) -> Result<Vec<HarnessThread>> {
    let mut client = connect(working_dir).await?;
    let result = list_with_client(&mut client).await;
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

async fn list_with_client(client: &mut AsyncClient) -> Result<Vec<HarnessThread>> {
    let mut threads = Vec::new();
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();

    loop {
        let params = ThreadListParams {
            archived: Some(false),
            cursor,
            limit: Some(PAGE_SIZE),
            sort_direction: Some(SortDirection::Desc),
            sort_key: Some(ThreadSortKey::Updated_at),
            ..Default::default()
        };
        let page: ThreadListResponse = timeout(
            STARTUP_TIMEOUT,
            client.request(codex_codes::protocol::methods::THREAD_LIST, &params),
        )
        .await
        .context("Codex thread listing timed out")??;
        threads.extend(
            page.data
                .into_iter()
                .filter(|thread| !thread.ephemeral)
                .map(|thread| to_summary(thread, None)),
        );

        match page.next_cursor {
            Some(next_cursor) if seen_cursors.insert(next_cursor.clone()) => {
                cursor = Some(next_cursor);
            }
            Some(_) => bail!("Codex returned a repeated thread-list cursor"),
            None => break,
        }
    }

    Ok(threads)
}

pub(super) async fn create(working_dir: &Path) -> Result<HarnessThread> {
    let mut client = connect(working_dir).await?;
    let result = async {
        let params = thread_params(working_dir)?;
        let response = timeout(STARTUP_TIMEOUT, client.thread_start(&params))
            .await
            .context("Codex thread creation timed out")??;
        Ok(to_summary(response.thread, Some(working_dir)))
    }
    .await;
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

pub(super) async fn load(working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
    let mut client = connect(working_dir).await?;
    let result = async {
        timeout(
            STARTUP_TIMEOUT,
            client.thread_resume(&ThreadResumeParams {
                thread_id: thread_id.to_owned(),
                ..Default::default()
            }),
        )
        .await
        .context("Codex thread loading timed out")??;

        let mut messages = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = HashSet::new();
        loop {
            let page = list_items(&mut client, thread_id, cursor.take()).await?;
            messages.extend(
                page.data
                    .into_iter()
                    .filter_map(|entry| normalize_history_item(entry.item)),
            );
            match page.next_cursor {
                Some(next_cursor) if seen_cursors.insert(next_cursor.clone()) => {
                    cursor = Some(next_cursor);
                }
                Some(_) => bail!("Codex returned a repeated thread-history cursor"),
                None => break,
            }
        }
        Ok(messages)
    }
    .await;
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

async fn list_items(
    client: &mut AsyncClient,
    thread_id: &str,
    cursor: Option<String>,
) -> Result<ThreadItemsListResponse> {
    let response = timeout(
        STARTUP_TIMEOUT,
        client.thread_items_list(&ThreadItemsListParams {
            cursor: cursor.map(ThreadItemsListCursor::Opaque),
            limit: Some(PAGE_SIZE as u32),
            thread_id: thread_id.to_owned(),
            ..Default::default()
        }),
    )
    .await
    .context("Codex thread history loading timed out")??;
    Ok(response)
}

fn to_summary(thread: Thread, fallback_working_dir: Option<&Path>) -> HarnessThread {
    HarnessThread {
        id: thread.id,
        name: thread.name,
        preview: thread.preview,
        working_dir: thread
            .cwd
            .as_str()
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from)
            .or_else(|| fallback_working_dir.map(Path::to_path_buf)),
    }
}

fn normalize_history_item(item: ThreadItem) -> Option<ThreadMessage> {
    let (id, content) = match item.payload {
        ThreadItemPayload::UserMessage { id, content, .. } => {
            let text = content
                .into_iter()
                .filter_map(|part| match part {
                    codex_codes::UserInput::Text { text, .. } => Some(text),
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
        } => {
            let content = ThreadMessageContent::Activity(AgentActivity {
                status: Some(command_status(status)),
                kind: AgentActivityKind::CommandExecution {
                    command,
                    output: aggregated_output.filter(|output| !output.is_empty()),
                    exit_code: exit_code.and_then(|code| i32::try_from(code).ok()),
                },
            });
            (id, content)
        }
        ThreadItemPayload::FileChange {
            id,
            changes,
            status,
        } => {
            let changes = file_changes(changes);
            let content = ThreadMessageContent::Activity(AgentActivity {
                status: Some(file_change_status(status)),
                kind: AgentActivityKind::FileChange { changes },
            });
            (id, content)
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
        _ => return None,
    };

    let is_empty = match &content {
        ThreadMessageContent::User { text } | ThreadMessageContent::Assistant { text } => {
            text.is_empty()
        }
        ThreadMessageContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution {
                command, output, ..
            } => command.is_empty() && output.as_deref().unwrap_or_default().is_empty(),
            AgentActivityKind::FileChange { changes } => changes.is_empty(),
            AgentActivityKind::ToolCall { input, output, .. }
            | AgentActivityKind::McpCall { input, output, .. } => {
                input.is_null() && output.as_deref().unwrap_or_default().is_empty()
            }
        },
    };
    if is_empty {
        return None;
    }
    Some(ThreadMessage { id, content })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_codes::{
        CommandExecutionStatus, PatchApplyStatus, PatchChangeKind, Thread, ThreadItem,
        ThreadItemPayload, UserInput,
    };
    use t2code_harness::{ActivityStatus, FileChange, FileChangeKind};

    #[test]
    fn thread_summary_keeps_its_working_directory() {
        let working_dir = Path::new("work").join("project");
        let codex_thread = Thread {
            cwd: serde_json::Value::String(working_dir.display().to_string()),
            ..Default::default()
        };
        assert_eq!(
            to_summary(codex_thread, None).working_dir,
            Some(working_dir.clone())
        );

        let thread_without_cwd = Thread::default();
        assert_eq!(
            to_summary(thread_without_cwd, Some(&working_dir)).working_dir,
            Some(working_dir)
        );
    }

    #[test]
    fn maps_saved_user_and_agent_messages_to_transcript_entries() {
        let user = normalize_history_item(ThreadItem::from(ThreadItemPayload::UserMessage {
            client_id: None,
            content: vec![
                UserInput::Text {
                    text: "first ".to_owned(),
                    text_elements: None,
                },
                UserInput::Text {
                    text: "prompt".to_owned(),
                    text_elements: None,
                },
            ],
            id: "user-1".to_owned(),
        }))
        .unwrap();
        assert_eq!(
            user.content,
            ThreadMessageContent::User {
                text: "first prompt".to_owned()
            }
        );

        let assistant = normalize_history_item(ThreadItem::from(ThreadItemPayload::AgentMessage {
            delivery: None,
            id: "assistant-1".to_owned(),
            memory_citation: None,
            moderation: None,
            phase: None,
            questions: None,
            text: "answer".to_owned(),
        }))
        .unwrap();
        assert_eq!(
            assistant.content,
            ThreadMessageContent::Assistant {
                text: "answer".to_owned()
            }
        );
    }

    #[test]
    fn keeps_saved_command_input_and_output_separate() {
        let message =
            normalize_history_item(ThreadItem::from(ThreadItemPayload::CommandExecution {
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
            }))
            .unwrap();

        assert_eq!(
            message.content,
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "cargo test --all".to_owned(),
                    output: Some("first\nsecond".to_owned()),
                    exit_code: Some(0),
                },
            })
        );
    }

    #[test]
    fn maps_saved_file_changes_to_structured_edits() {
        let message = normalize_history_item(ThreadItem::from(ThreadItemPayload::FileChange {
            changes: vec![
                codex_codes::FileUpdateChange {
                    path: "src/new.rs".to_owned(),
                    kind: PatchChangeKind::Add,
                    diff: "+fn main() {}".to_owned(),
                },
                codex_codes::FileUpdateChange {
                    path: "src/old.rs".to_owned(),
                    kind: PatchChangeKind::Update {
                        move_path: Some("src/renamed.rs".to_owned()),
                    },
                    diff: "rename".to_owned(),
                },
                codex_codes::FileUpdateChange {
                    path: "src/removed.rs".to_owned(),
                    kind: PatchChangeKind::Delete,
                    diff: "-old".to_owned(),
                },
            ],
            id: "file-change-1".to_owned(),
            status: PatchApplyStatus::Declined,
        }))
        .unwrap();

        assert_eq!(
            message.content,
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Denied),
                kind: AgentActivityKind::FileChange {
                    changes: vec![
                        FileChange {
                            path: "src/new.rs".to_owned(),
                            kind: FileChangeKind::Added,
                            diff: "+fn main() {}".to_owned(),
                        },
                        FileChange {
                            path: "src/old.rs".to_owned(),
                            kind: FileChangeKind::Renamed {
                                to: "src/renamed.rs".to_owned(),
                            },
                            diff: "rename".to_owned(),
                        },
                        FileChange {
                            path: "src/removed.rs".to_owned(),
                            kind: FileChangeKind::Deleted,
                            diff: "-old".to_owned(),
                        },
                    ],
                },
            })
        );
    }

    #[test]
    fn maps_saved_mcp_results_and_errors_to_activity_output() {
        let result_item = serde_json::from_value::<ThreadItem>(serde_json::json!({
            "id": "mcp-result",
            "type": "mcpToolCall",
            "server": "docs",
            "tool": "search",
            "arguments": {"query": "rust enum"},
            "status": "completed",
            "result": {
                "content": [
                    {"type": "text", "text": "first result"},
                    {"type": "text", "text": "second result"}
                ],
                "structuredContent": {}
            }
        }))
        .unwrap();
        let result = normalize_history_item(result_item).unwrap();
        assert_eq!(
            result.content,
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::McpCall {
                    server: "docs".to_owned(),
                    tool: "search".to_owned(),
                    input: serde_json::json!({"query": "rust enum"}),
                    output: Some("first result\nsecond result".to_owned()),
                },
            })
        );

        let error_item = serde_json::from_value::<ThreadItem>(serde_json::json!({
            "id": "mcp-error",
            "type": "mcpToolCall",
            "server": "docs",
            "tool": "search",
            "arguments": null,
            "status": "failed",
            "error": {"message": "server unavailable"}
        }))
        .unwrap();
        let error = normalize_history_item(error_item).unwrap();
        assert!(matches!(
            error.content,
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Failed),
                kind: AgentActivityKind::McpCall {
                    output: Some(output), ..
                },
            }) if output == "server unavailable"
        ));
    }

    #[test]
    fn omits_empty_messages_and_nonconversational_history_items() {
        let empty_message = ThreadItem::from(ThreadItemPayload::AgentMessage {
            delivery: None,
            id: "empty-message".to_owned(),
            memory_citation: None,
            moderation: None,
            phase: None,
            questions: None,
            text: String::new(),
        });
        let plan = ThreadItem::from(ThreadItemPayload::Plan {
            id: "plan-1".to_owned(),
            text: "Internal plan".to_owned(),
        });

        assert!(normalize_history_item(empty_message).is_none());
        assert!(normalize_history_item(plan).is_none());
    }
}
