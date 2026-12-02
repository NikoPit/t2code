use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use codex_codes::{
    AsyncClient, ModelListParams, ModelListResponse, SortDirection, Thread, ThreadDeleteParams,
    ThreadListParams, ThreadListResponse, ThreadSortKey,
};
use tokio::time::timeout;

use t2code_harness::HarnessThread;

use super::native::{STARTUP_TIMEOUT, connect};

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
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();
    loop {
        let params = ModelListParams {
            cursor,
            limit: Some(PAGE_SIZE),
            model_provider: model_provider.clone(),
            ..Default::default()
        };
        let page: ModelListResponse = timeout(
            STARTUP_TIMEOUT,
            client.request(codex_codes::protocol::methods::MODEL_LIST, &params),
        )
        .await
        .context("Codex model listing timed out")??;
        for model in page.data {
            if model.display_name.trim().is_empty() {
                continue;
            }
            display_names.insert(model.id, model.display_name.clone());
            display_names.insert(model.model, model.display_name);
        }
        match page.next_cursor {
            Some(next_cursor) if seen_cursors.insert(next_cursor.clone()) => {
                cursor = Some(next_cursor);
            }
            Some(_) => bail!("Codex returned a repeated model-list cursor"),
            None => break,
        }
    }
    Ok(display_names)
}

fn display_model_name(model_id: &str, display_names: &HashMap<String, String>) -> String {
    display_names
        .get(model_id)
        .cloned()
        .unwrap_or_else(|| model_id.to_owned())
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
    use super::*;
    use codex_codes::{ReasoningEffort, Thread};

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
}
