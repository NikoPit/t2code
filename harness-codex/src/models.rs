use std::{collections::HashSet, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use codex_codes::{AsyncClient, ConfigReadParams, ModelListParams, ModelListResponse};
use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningLevel};
use tokio::time::timeout;

use super::native::{STARTUP_TIMEOUT, connect};

pub(super) async fn list(working_dir: &Path) -> Result<ModelCatalog> {
    let mut client = connect(working_dir).await?;
    let result = list_with_client(&mut client, working_dir).await;
    let _ = timeout(Duration::from_secs(2), client.shutdown()).await;
    result
}

async fn list_with_client(client: &mut AsyncClient, working_dir: &Path) -> Result<ModelCatalog> {
    let config: codex_codes::ConfigReadResponse = timeout(
        STARTUP_TIMEOUT,
        client.request(
            codex_codes::protocol::methods::CONFIG_READ,
            &ConfigReadParams {
                cwd: Some(
                    working_dir
                        .to_str()
                        .context("Codex requires a UTF-8 working directory")?
                        .to_owned(),
                ),
                include_layers: Some(false),
            },
        ),
    )
    .await
    .context("Codex configuration loading timed out")??;
    let config = config.config;
    let mut catalog = ModelCatalog {
        defaults: ModelSettings {
            model: config.model,
            reasoning_effort: config.model_reasoning_effort.map(|effort| effort.0),
        },
        ..ModelCatalog::default()
    };
    let mut cursor = None;
    let mut cursors = HashSet::new();
    loop {
        let page: ModelListResponse = timeout(
            STARTUP_TIMEOUT,
            client.request(
                codex_codes::protocol::methods::MODEL_LIST,
                &ModelListParams {
                    cursor,
                    limit: Some(100),
                    model_provider: config.model_provider.clone(),
                    ..Default::default()
                },
            ),
        )
        .await
        .context("Codex model listing timed out")??;
        catalog
            .models
            .extend(page.data.into_iter().filter_map(to_model));
        match page.next_cursor {
            Some(next) if cursors.insert(next.clone()) => cursor = Some(next),
            Some(_) => bail!("Codex returned a repeated model-list cursor"),
            None => break,
        }
    }
    if catalog.defaults.model.is_none() {
        catalog.defaults.model = catalog
            .models
            .iter()
            .find(|model| model.is_default)
            .map(|model| model.id.clone());
    }
    if catalog.defaults.reasoning_effort.is_none() {
        catalog.defaults.reasoning_effort = catalog
            .models
            .iter()
            .find(|model| Some(&model.id) == catalog.defaults.model.as_ref())
            .and_then(|model| model.default_reasoning_level.clone());
    }
    Ok(catalog)
}

fn to_model(model: codex_codes::Model) -> Option<HarnessModel> {
    if model.hidden {
        return None;
    }
    let id = if model.model.trim().is_empty() {
        model.id
    } else {
        model.model
    };
    if id.trim().is_empty() {
        return None;
    }
    Some(HarnessModel {
        name: if model.display_name.trim().is_empty() {
            id.clone()
        } else {
            model.display_name
        },
        id,
        description: model.description,
        reasoning_levels: model
            .supported_reasoning_efforts
            .into_iter()
            .map(|level| ReasoningLevel {
                id: level.reasoning_effort.0,
                description: level.description,
            })
            .collect(),
        default_reasoning_level: (!model.default_reasoning_effort.0.is_empty())
            .then_some(model.default_reasoning_effort.0),
        is_default: model.is_default,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    #[ignore = "requires installed, authenticated Codex; reads models without creating a thread or sending a prompt"]
    async fn installed_codex_returns_a_model_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = list(directory.path()).await.unwrap();
        assert!(!catalog.models.is_empty());
        assert!(
            catalog
                .models
                .iter()
                .all(|model| !model.id.is_empty() && !model.name.is_empty())
        );
    }

    #[test]
    fn catalog_keeps_backend_ids_supported_levels_and_model_defaults() {
        let model: codex_codes::Model = serde_json::from_value(json!({
            "id": "catalog-alias", "model": "backend-model", "displayName": "Friendly model",
            "description": "A model", "isDefault": true, "defaultReasoningEffort": "high",
            "supportedReasoningEfforts": [{"reasoningEffort": "high", "description": "Think longer"}]
        })).unwrap();
        let mut hidden = model.clone();
        hidden.hidden = true;
        assert!(to_model(hidden).is_none());
        let model = to_model(model).unwrap();
        assert_eq!(model.id, "backend-model");
        assert_eq!(model.name, "Friendly model");
        assert!(model.settings(Some("low")).is_err());
        let settings = model.settings(None).unwrap();
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
    }
}
