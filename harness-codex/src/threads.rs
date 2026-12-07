use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use codex_codes::{
    AsyncClient, SortDirection, Thread, ThreadDeleteParams, ThreadItemsListCursor,
    ThreadItemsListParams, ThreadItemsListResponse, ThreadListParams, ThreadListResponse,
    ThreadResumeParams, ThreadSortKey,
};
use tokio::time::timeout;

use t2code_harness::{HarnessThread, ModelSettings, ThreadMessage};

use super::items::normalize_history_items;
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
        threads.extend(page.data.into_iter().filter(|thread| !thread.ephemeral));

        match page.next_cursor {
            Some(next_cursor) if seen_cursors.insert(next_cursor.clone()) => {
                cursor = Some(next_cursor);
            }
            Some(_) => bail!("Codex returned a repeated thread-list cursor"),
            None => break,
        }
    }

    let providers = threads
        .iter()
        .map(|thread| thread.model_provider.clone())
        .collect::<HashSet<_>>();
    let mut display_names_by_provider = HashMap::new();
    for provider in providers {
        let provider_param = (!provider.is_empty()).then_some(provider.clone());
        if let Ok(display_names) = model_display_names(client, provider_param).await {
            display_names_by_provider.insert(provider, display_names);
        }
    }

    Ok(threads
        .into_iter()
        .map(|thread| {
            let provider = thread.model_provider.clone();
            let mut summary = to_summary(thread, None);
            if let Some(display_names) = display_names_by_provider.get(&provider) {
                summary.model = display_model_name(&summary.model, display_names);
            }
            summary
        })
        .collect())
}

pub(super) async fn create(working_dir: &Path, settings: &ModelSettings) -> Result<HarnessThread> {
    let mut client = connect(working_dir).await?;
    let result = async {
        let mut params = thread_params(working_dir)?;
        super::models::apply_settings(&mut params, settings);
        let response = timeout(STARTUP_TIMEOUT, client.thread_start(&params))
            .await
            .context("Codex thread creation timed out")??;
        let model_provider = response.model_provider.clone();
        let mut summary = to_summary(response.thread, Some(working_dir));
        if summary.model == "unknown" && !response.model.trim().is_empty() {
            summary.model = response.model;
        }
        let provider = (!model_provider.is_empty()).then_some(model_provider);
        if let Ok(display_names) = model_display_names(&mut client, provider).await {
            summary.model = display_model_name(&summary.model, &display_names);
        }
        if summary.reasoning_effort == "default" {
            summary.reasoning_effort = response
                .reasoning_effort
                .map(|effort| effort.0)
                .filter(|effort| !effort.trim().is_empty())
                .unwrap_or_else(|| "default".to_owned());
        }
        Ok(summary)
    }
    .await;
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

pub(super) async fn delete(working_dir: &Path, thread_id: &str) -> Result<()> {
    let mut client = connect(working_dir).await?;
    let result = async {
        timeout(
            STARTUP_TIMEOUT,
            client.thread_delete(&ThreadDeleteParams {
                thread_id: thread_id.to_owned(),
            }),
        )
        .await
        .context("Codex thread deletion timed out")??;
        Ok(())
    }
    .await;
    let _ = timeout(SHUTDOWN_TIMEOUT, client.shutdown()).await;
    result
}

async fn model_display_names(
    client: &mut AsyncClient,
    model_provider: Option<String>,
) -> Result<HashMap<String, String>> {
    let mut display_names = HashMap::new();
    for model in super::models::list_with_client(client, model_provider).await? {
        if model.display_name.trim().is_empty() {
            continue;
        }
        display_names.insert(model.id, model.display_name.clone());
        display_names.insert(model.model, model.display_name);
    }
    Ok(display_names)
}

fn display_model_name(model_id: &str, display_names: &HashMap<String, String>) -> String {
    display_names
        .get(model_id)
        .cloned()
        .unwrap_or_else(|| model_id.to_owned())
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

        let mut items = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = HashSet::new();
        loop {
            let page = list_items(&mut client, thread_id, cursor.take()).await?;
            items.extend(page.data.into_iter().map(|entry| entry.item));
            match page.next_cursor {
                Some(next_cursor) if seen_cursors.insert(next_cursor.clone()) => {
                    cursor = Some(next_cursor);
                }
                Some(_) => bail!("Codex returned a repeated thread-history cursor"),
                None => break,
            }
        }
        Ok(normalize_history_items(items))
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
        model: thread
            .model
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_owned()),
        reasoning_effort: thread
            .reasoning_effort
            .map(|effort| effort.0)
            .filter(|effort| !effort.trim().is_empty())
            .unwrap_or_else(|| "default".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::items::normalize_history_item;
    use super::*;
    use codex_codes::{
        CommandExecutionStatus, PatchApplyStatus, PatchChangeKind, ReasoningEffort, Thread,
        ThreadItem, ThreadItemPayload, UserInput,
    };
    use t2code_harness::{
        ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind,
        ThreadMessageContent,
    };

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
    fn thread_summary_preserves_model_and_reasoning_effort() {
        let thread = Thread {
            model: Some("gpt-6.1-sol".to_owned()),
            reasoning_effort: Some(ReasoningEffort("xhigh".to_owned())),
            ..Default::default()
        };

        let summary = to_summary(thread, None);

        assert_eq!(summary.model, "gpt-6.1-sol");
        assert_eq!(summary.reasoning_effort, "xhigh");
    }

    #[test]
    fn model_names_use_the_codex_catalog_label_and_keep_unknown_ids() {
        let display_names = HashMap::from([("gpt-6.1-sol".to_owned(), "GPT-6.1-Sol".to_owned())]);

        assert_eq!(
            display_model_name("gpt-6.1-sol", &display_names),
            "GPT-6.1-Sol"
        );
        assert_eq!(
            display_model_name("custom-model", &display_names),
            "custom-model"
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
        .pop()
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
        .pop()
        .unwrap();
        assert_eq!(
            assistant.content,
            ThreadMessageContent::Assistant {
                blocks: vec![t2code_harness::AssistantContentBlock::Markdown(
                    "answer".to_owned()
                )]
            }
        );
    }

    #[test]
    fn combines_codex_image_items_into_ordered_assistant_content() {
        let assistant = ThreadItem::from(ThreadItemPayload::AgentMessage {
            delivery: None,
            id: "assistant-1".to_owned(),
            memory_citation: None,
            moderation: None,
            phase: None,
            questions: None,
            text: "Before ![first](first.png), between ![second](second.png), after.".to_owned(),
        });
        let first_image = serde_json::from_value::<ThreadItem>(serde_json::json!({
            "id": "image-1",
            "type": "imageGeneration",
            "status": "completed",
            "result": "aGVsbG8="
        }))
        .unwrap();
        let second_image = serde_json::from_value::<ThreadItem>(serde_json::json!({
            "id": "image-2",
            "type": "imageGeneration",
            "status": "completed",
            "result": "d29ybGQ="
        }))
        .unwrap();

        let messages = normalize_history_items([assistant, first_image, second_image]);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::Assistant {
                blocks: vec![
                    t2code_harness::AssistantContentBlock::Markdown("Before ".to_owned()),
                    t2code_harness::AssistantContentBlock::Image {
                        source: t2code_harness::ImageSource::Base64("aGVsbG8=".to_owned()),
                        alt_text: "first".to_owned(),
                    },
                    t2code_harness::AssistantContentBlock::Markdown(", between ".to_owned()),
                    t2code_harness::AssistantContentBlock::Image {
                        source: t2code_harness::ImageSource::Base64("d29ybGQ=".to_owned()),
                        alt_text: "second".to_owned(),
                    },
                    t2code_harness::AssistantContentBlock::Markdown(", after.".to_owned()),
                ]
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
            .pop()
            .unwrap();

        assert_eq!(
            message.content,
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "cargo test --all".to_owned(),
                    display_command: None,
                    output: Some("first\nsecond".to_owned()),
                    exit_code: Some(0),
                },
            })
        );
    }

    #[test]
    fn preserves_original_commands_and_derives_display_for_history() {
        let command = "/bin/zsh -lc 'cargo test --all'";
        let item = serde_json::from_value::<ThreadItem>(serde_json::json!({
            "id": "tool-1",
            "type": "commandExecution",
            "command": command,
            "commandActions": [],
            "cwd": null,
            "status": "completed"
        }))
        .unwrap();
        let message = normalize_history_item(item).pop().unwrap();

        assert!(matches!(
            message.content,
            ThreadMessageContent::Activity(AgentActivity {
                kind: AgentActivityKind::CommandExecution {
                    command: original,
                    display_command: Some(display),
                    ..
                },
                ..
            }) if original == command && display == "cargo test --all"
        ));
    }

    #[test]
    fn maps_saved_file_changes_to_structured_edits() {
        let item = ThreadItem::from(ThreadItemPayload::FileChange {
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
                    diff: String::new(),
                },
                codex_codes::FileUpdateChange {
                    path: "src/removed.rs".to_owned(),
                    kind: PatchChangeKind::Delete,
                    diff: "-old".to_owned(),
                },
            ],
            id: "file-change-1".to_owned(),
            status: PatchApplyStatus::Declined,
        });
        let live_events = super::super::events::normalize_notification(
            codex_codes::Notification::from_envelope(
                "item/completed",
                Some(serde_json::json!({"item": item})),
            )
            .unwrap(),
        );
        let messages = normalize_history_item(item);
        let live_messages = live_events
            .into_iter()
            .map(|event| match event {
                t2code_harness::RunEvent::Activity { item_id, activity } => ThreadMessage {
                    id: item_id,
                    content: ThreadMessageContent::Activity(activity),
                },
                other => panic!("unexpected event: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(messages, live_messages);

        assert_eq!(
            messages,
            vec![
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
                    diff: String::new(),
                },
                FileChange {
                    path: "src/removed.rs".to_owned(),
                    kind: FileChangeKind::Deleted,
                    diff: "-old".to_owned(),
                },
            ]
            .into_iter()
            .map(|change| ThreadMessage {
                id: format!("file-change-1:file:{}", change.path),
                content: ThreadMessageContent::Activity(AgentActivity {
                    status: Some(ActivityStatus::Denied),
                    kind: AgentActivityKind::FileChange { change },
                }),
            })
            .collect::<Vec<_>>()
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
        let result = normalize_history_item(result_item).pop().unwrap();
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
        let error = normalize_history_item(error_item).pop().unwrap();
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
        let empty_patch = ThreadItem::from(ThreadItemPayload::FileChange {
            id: "empty-patch".to_owned(),
            changes: Vec::new(),
            status: PatchApplyStatus::Completed,
        });

        assert!(normalize_history_item(empty_message).is_empty());
        assert!(normalize_history_item(plan).is_empty());
        assert!(normalize_history_item(empty_patch).is_empty());
    }
}
