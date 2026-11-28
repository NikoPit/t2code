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

use crate::harness::{HarnessThread, ThreadMessage, ThreadMessageRole};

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
    let (id, role, text) = match item.payload {
        ThreadItemPayload::UserMessage { id, content, .. } => {
            let text = content
                .into_iter()
                .filter_map(|part| match part {
                    codex_codes::UserInput::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            (id, ThreadMessageRole::User, text)
        }
        ThreadItemPayload::AgentMessage { id, text, .. } => {
            (id, ThreadMessageRole::Assistant, text)
        }
        ThreadItemPayload::CommandExecution {
            id,
            command,
            aggregated_output,
            exit_code,
            ..
        } => {
            let mut text = command;
            if let Some(output) = aggregated_output.filter(|output| !output.is_empty()) {
                text.push('\n');
                text.push_str(&output);
            }
            if let Some(code) = exit_code.filter(|code| *code != 0) {
                text.push_str(&format!("\nExit code: {code}"));
            }
            (id, ThreadMessageRole::Tool, text)
        }
        ThreadItemPayload::FileChange { id, changes, .. } => {
            let paths = changes
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            (
                id,
                ThreadMessageRole::Tool,
                format!("File changes: {paths}"),
            )
        }
        ThreadItemPayload::McpToolCall {
            id, server, tool, ..
        } => (id, ThreadMessageRole::Tool, format!("{server}.{tool}")),
        _ => return None,
    };

    if text.is_empty() {
        return None;
    }
    Some(ThreadMessage { id, role, text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_codes::{Thread, ThreadItem, ThreadItemPayload, UserInput};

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
        assert_eq!(user.role, ThreadMessageRole::User);
        assert_eq!(user.text, "first prompt");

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
        assert_eq!(assistant.role, ThreadMessageRole::Assistant);
        assert_eq!(assistant.text, "answer");
    }
}
