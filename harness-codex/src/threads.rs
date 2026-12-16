//! Thread, model and history operations built on the app-server protocol.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use serde_json::json;
use t2code_harness::{
    HarnessId, HarnessModel, HarnessThread, LoadedThread, ModelCatalog, ModelSettings,
    ReasoningEffort,
};

use crate::{
    connection::{Connection, PAGE_LIMIT},
    error,
    schema::{
        ConfigReadResponse, Model, ModelListResponse, THREAD_SOURCE_KINDS, Thread, ThreadItem,
        ThreadItemsListResponse, ThreadListResponse, ThreadReadResponse, ThreadResponse,
        ThreadTurnsListResponse, Turn,
    },
    transcript,
};

/// Lists the threads the server knows about, across every source kind a user's own work uses.
pub(crate) async fn list(
    connection: &Connection,
    harness_id: &'static str,
) -> Result<Vec<HarnessThread>> {
    let mut threads = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let page: ThreadListResponse = serde_json::from_value(
            connection
                .request(
                    "thread/list",
                    json!({
                        "sourceKinds": THREAD_SOURCE_KINDS,
                        "limit": PAGE_LIMIT,
                        "cursor": cursor,
                    }),
                )
                .await?,
        )?;
        threads.extend(page.data.into_iter().map(thread_record(harness_id)));
        match page.next_cursor {
            Some(next) if seen.insert(next.clone()) => cursor = Some(next),
            Some(_) => bail!("codex returned a repeated thread-list cursor"),
            None => break,
        }
    }
    Ok(threads)
}

fn thread_record(harness_id: &'static str) -> impl Fn(Thread) -> HarnessThread {
    move |thread| HarnessThread {
        id: thread.id,
        harness_id: HarnessId::from(harness_id),
        updated_at: (thread.updated_at > 0)
            .then(|| UNIX_EPOCH + Duration::from_secs(thread.updated_at as u64)),
        name: thread.name.filter(|name| !name.trim().is_empty()),
        preview: thread.preview,
        working_dir: thread
            .cwd
            .filter(|cwd| !cwd.trim().is_empty())
            .map(PathBuf::from),
        model: thread.model.filter(|model| !model.trim().is_empty()),
        reasoning_effort: thread
            .reasoning_effort
            .filter(|effort| !effort.trim().is_empty()),
    }
}

/// Reads the model catalog and the defaults the server is configured with.
pub(crate) async fn models(connection: &Connection, cwd: &Path) -> Result<ModelCatalog> {
    let mut raw = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let page: ModelListResponse = serde_json::from_value(
            connection
                .request(
                    "model/list",
                    json!({ "cursor": cursor, "limit": PAGE_LIMIT }),
                )
                .await?,
        )?;
        raw.extend(page.data);
        match page.next_cursor {
            Some(next) if seen.insert(next.clone()) => cursor = Some(next),
            Some(_) => bail!("codex returned a repeated model-list cursor"),
            None => break,
        }
    }

    // The configured defaults are a nicety: a server that cannot read its config still lists models.
    let config = match connection
        .request("config/read", json!({ "cwd": cwd }))
        .await
    {
        Ok(value) => serde_json::from_value::<ConfigReadResponse>(value).unwrap_or_default(),
        Err(_) => ConfigReadResponse::default(),
    };

    Ok(catalog(raw, &config))
}

fn catalog(raw: Vec<Model>, config: &ConfigReadResponse) -> ModelCatalog {
    let models = raw
        .iter()
        .map(|model| HarnessModel {
            id: model.id.clone(),
            display_name: if model.display_name.trim().is_empty() {
                model.id.clone()
            } else {
                model.display_name.clone()
            },
            reasoning_efforts: model
                .supported_reasoning_efforts
                .iter()
                .map(|effort| ReasoningEffort {
                    effort: effort.reasoning_effort.clone(),
                    description: effort.description.clone(),
                })
                .collect(),
            default_reasoning_effort: model
                .default_reasoning_effort
                .clone()
                .filter(|effort| !effort.trim().is_empty()),
        })
        .collect::<Vec<_>>();

    let default_model = config
        .config
        .model
        .clone()
        .filter(|model| models.iter().any(|entry| entry.id == *model))
        .or_else(|| {
            raw.iter()
                .find(|model| model.is_default)
                .map(|model| model.id.clone())
        })
        .or_else(|| models.first().map(|model| model.id.clone()));

    let default_effort = config
        .config
        .model_reasoning_effort
        .clone()
        .filter(|effort| !effort.trim().is_empty())
        .or_else(|| {
            let model = default_model.as_deref()?;
            models
                .iter()
                .find(|entry| entry.id == model)
                .and_then(|entry| entry.default_reasoning_effort.clone())
        });

    ModelCatalog {
        models,
        default_settings: ModelSettings {
            model: default_model,
            reasoning_effort: default_effort,
        },
    }
}

/// Starts a new thread and applies the requested model and reasoning effort to it.
pub(crate) async fn create(
    connection: &Connection,
    cwd: &Path,
    working_dir: &Path,
    settings: &ModelSettings,
    harness_id: &'static str,
) -> Result<HarnessThread> {
    let model = settings
        .model
        .clone()
        .filter(|model| !model.trim().is_empty());
    let started: ThreadResponse = serde_json::from_value(
        connection
            .request("thread/start", json!({ "cwd": cwd, "model": model }))
            .await?,
    )?;
    let id = started.thread.id;

    let effort = settings
        .reasoning_effort
        .clone()
        .filter(|effort| !effort.trim().is_empty());
    // A reasoning effort is only stored when the server accepts it for the chosen model, so a value
    // the picker offered but the server rejects never shows up as the thread's setting.
    let applied = match &effort {
        Some(effort) => connection
            .request(
                "thread/settings/update",
                json!({ "threadId": id, "effort": effort }),
            )
            .await
            .is_ok(),
        None => false,
    };

    // Release the writer this connection took, so the session that opens the thread can resume it.
    unsubscribe(connection, &id).await;

    Ok(HarnessThread {
        id,
        harness_id: HarnessId::from(harness_id),
        updated_at: Some(SystemTime::now()),
        name: None,
        preview: String::new(),
        working_dir: Some(working_dir.to_path_buf()),
        model: model.or_else(|| non_empty(started.model)),
        reasoning_effort: if applied {
            effort
        } else {
            non_empty(started.reasoning_effort)
        },
    })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Archives a thread. Threads the server no longer has stored are treated as archived already.
pub(crate) async fn archive(connection: &Connection, thread_id: &str) -> Result<()> {
    match connection
        .request("thread/archive", json!({ "threadId": thread_id }))
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if is_missing_thread(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

fn is_missing_thread(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<error::RpcError>()
        .is_some_and(error::is_not_found)
}

/// Loads a thread's whole history from the paginated turn and item lists.
///
/// A thread started moments ago has no stored rollout until its first turn finishes, so the server
/// reports it as missing. That is an empty history, not a failure.
pub(crate) async fn load(connection: &Connection, thread_id: &str) -> Result<LoadedThread> {
    let read = match connection
        .request(
            "thread/read",
            json!({ "threadId": thread_id, "includeTurns": false }),
        )
        .await
    {
        Ok(value) => serde_json::from_value::<ThreadReadResponse>(value)?,
        Err(error) if is_missing_thread(&error) => return Ok(LoadedThread::default()),
        Err(error) => return Err(error),
    };

    let mut turns = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let page: ThreadTurnsListResponse = serde_json::from_value(
            connection
                .request(
                    "thread/turns/list",
                    json!({
                        "threadId": thread_id,
                        "limit": PAGE_LIMIT,
                        "itemsView": "full",
                        "cursor": cursor,
                    }),
                )
                .await?,
        )?;
        turns.extend(page.data);
        match page.next_cursor {
            Some(next) if seen.insert(next.clone()) => cursor = Some(next),
            Some(_) => bail!("codex returned a repeated turn-list cursor"),
            None => break,
        }
    }
    // Turns arrive newest first; the transcript reads oldest first.
    turns.reverse();

    let mut items = Vec::new();
    for turn in turns {
        if turn.has_full_items() {
            items.extend(turn.items.iter().filter_map(ThreadItem::parse));
        } else {
            items.extend(turn_items(connection, thread_id, &turn).await?);
        }
    }

    let mut messages = Vec::new();
    transcript::replay(items, &mut messages);
    Ok(LoadedThread {
        messages,
        context_usage: None,
        title: non_empty(read.thread.name),
    })
}

async fn turn_items(
    connection: &Connection,
    thread_id: &str,
    turn: &Turn,
) -> Result<Vec<ThreadItem>> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let page: ThreadItemsListResponse = serde_json::from_value(
            connection
                .request(
                    "thread/items/list",
                    json!({
                        "threadId": thread_id,
                        "turnId": turn.id,
                        "limit": PAGE_LIMIT,
                        "sortDirection": "ascending",
                        "cursor": cursor,
                    }),
                )
                .await?,
        )?;
        items.extend(
            page.data
                .into_iter()
                .filter_map(|entry| ThreadItem::parse(&entry.item)),
        );
        match page.next_cursor {
            Some(next) if seen.insert(next.clone()) => cursor = Some(next),
            Some(_) => bail!("codex returned a repeated item-list cursor"),
            None => break,
        }
    }
    Ok(items)
}

/// The thread a session ended up on after opening.
pub(crate) enum Opened {
    /// The server resumed the thread the caller asked for.
    Resumed(Thread),
    /// The server had no history for the requested id, so a new thread was started.
    Started(Thread),
}

/// Resumes the requested thread, starting a new one when the request cannot be honored.
pub(crate) async fn resume_or_start(
    connection: &Connection,
    cwd: &Path,
    thread_id: &str,
) -> Result<Opened> {
    if !thread_id.is_empty() {
        match connection
            .request(
                "thread/resume",
                json!({ "threadId": thread_id, "cwd": cwd, "excludeTurns": true }),
            )
            .await
        {
            Ok(value) => {
                let resumed: ThreadResponse = serde_json::from_value(value)?;
                return Ok(Opened::Resumed(resumed.thread));
            }
            // The id has no stored rollout, either because the thread was created moments ago and
            // its first turn has not run yet, or because the history is gone. Both mean a fresh
            // thread is the only way to continue.
            Err(error) if is_missing_thread(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let started: ThreadResponse = serde_json::from_value(
        connection
            .request("thread/start", json!({ "cwd": cwd }))
            .await?,
    )?;
    Ok(Opened::Started(started.thread))
}

/// Forks a thread on the server and releases the writer the fork takes.
pub(crate) async fn fork(connection: &Connection, thread_id: &str, cwd: &Path) -> Result<String> {
    let value = match connection
        .request(
            "thread/fork",
            json!({ "threadId": thread_id, "cwd": cwd, "excludeTurns": true }),
        )
        .await
    {
        Ok(value) => value,
        // Forking copies stored history, so a thread without any cannot be forked.
        Err(error) if is_missing_thread(&error) => {
            bail!("this conversation has no saved history to fork yet")
        }
        Err(error) => return Err(error),
    };
    let forked: ThreadResponse = serde_json::from_value(value)?;
    let id = forked.thread.id;
    unsubscribe(connection, &id).await;
    Ok(id)
}

/// Releases the thread this connection holds, so another client can resume it.
pub(crate) async fn unsubscribe(connection: &Connection, thread_id: &str) {
    let _ = connection
        .request("thread/unsubscribe", json!({ "threadId": thread_id }))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn model(id: &str, efforts: &[(&str, &str)], default: &str) -> Value {
        json!({
            "id": id,
            "displayName": id.to_uppercase(),
            "supportedReasoningEfforts": efforts
                .iter()
                .map(|(effort, description)| json!({
                    "reasoningEffort": effort,
                    "description": description,
                }))
                .collect::<Vec<_>>(),
            "defaultReasoningEffort": default,
            "isDefault": false,
        })
    }

    #[test]
    fn maps_models_with_their_reasoning_efforts_and_configured_defaults() {
        let raw = serde_json::from_value::<Vec<Model>>(json!([
            model(
                "gpt-6.3-astra",
                &[("low", "Fast"), ("high", "Thorough")],
                "low"
            ),
            model("gpt-5.1-codex-mini", &[("low", "Fast")], "low"),
        ]))
        .expect("models parse");
        let config: ConfigReadResponse = serde_json::from_value(json!({
            "config": {
                "model": "gpt-5.1-codex-mini",
                "model_reasoning_effort": "low",
            },
        }))
        .expect("config parses");

        let catalog = catalog(raw, &config);
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].display_name, "GPT-6.3-ASTRA");
        assert_eq!(
            catalog.models[0].reasoning_efforts,
            vec![
                ReasoningEffort {
                    effort: "low".to_owned(),
                    description: "Fast".to_owned(),
                },
                ReasoningEffort {
                    effort: "high".to_owned(),
                    description: "Thorough".to_owned(),
                },
            ]
        );
        assert_eq!(
            catalog.models[0].default_reasoning_effort.as_deref(),
            Some("low")
        );
        assert_eq!(
            catalog.default_settings,
            ModelSettings {
                model: Some("gpt-5.1-codex-mini".to_owned()),
                reasoning_effort: Some("low".to_owned()),
            }
        );
    }

    #[test]
    fn falls_back_to_the_catalog_default_when_the_configured_model_is_unknown() {
        let raw = serde_json::from_value::<Vec<Model>>(json!([model(
            "gpt-6.3-astra",
            &[("low", "Fast")],
            "low"
        ),]))
        .expect("models parse");
        let config: ConfigReadResponse = serde_json::from_value(json!({
            "config": {"model": "removed-model"},
        }))
        .expect("config parses");

        let catalog = catalog(raw, &config);
        assert_eq!(
            catalog.default_settings.model.as_deref(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(
            catalog.default_settings.reasoning_effort.as_deref(),
            Some("low")
        );
    }

    #[test]
    fn threads_report_their_working_directory_and_effort() {
        let thread: Thread = serde_json::from_value(json!({
            "id": "01a27dc3-e913-75f3-9049-c55751e2b28d",
            "preview": "Approval review",
            "name": "  ",
            "cwd": "/tmp/project",
            "updatedAt": 1_797_405_061,
            "model": "gpt-6.3-astra",
            "reasoningEffort": "low",
        }))
        .expect("thread parses");

        let record = thread_record("codex")(thread);
        assert_eq!(record.id, "01a27dc3-e913-75f3-9049-c55751e2b28d");
        assert_eq!(record.harness_id, HarnessId::from("codex"));
        assert_eq!(record.name, None);
        assert_eq!(record.preview, "Approval review");
        assert_eq!(record.working_dir, Some(PathBuf::from("/tmp/project")));
        assert_eq!(record.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(record.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(
            record.updated_at,
            Some(UNIX_EPOCH + Duration::from_secs(1_797_405_061))
        );
    }
}
