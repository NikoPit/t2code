use std::{collections::HashSet, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use codex_codes::{
    AsyncClient, Config, ConfigReadParams, ConfigReadResponse, Model, ModelListParams,
    ModelListResponse, ThreadStartParams,
};
use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort};
use tokio::time::timeout;

use super::session::{STARTUP_TIMEOUT, connect};

pub(super) async fn list(working_dir: &Path) -> Result<ModelCatalog> {
    let mut client = connect(working_dir).await?;
    let result = async {
        let config: ConfigReadResponse = timeout(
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
                    ..Default::default()
                },
            ),
        )
        .await
        .context("Codex configuration read timed out")??;
        let models = list_with_client(&mut client, config.config.model_provider.clone()).await?;
        catalog(models, config.config)
    }
    .await;
    let _ = timeout(Duration::from_secs(2), client.shutdown()).await;
    result
}

pub(super) async fn list_with_client(
    client: &mut AsyncClient,
    model_provider: Option<String>,
) -> Result<Vec<Model>> {
    let mut models = Vec::new();
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();
    loop {
        let page: ModelListResponse = timeout(
            STARTUP_TIMEOUT,
            client.request(
                codex_codes::protocol::methods::MODEL_LIST,
                &ModelListParams {
                    cursor,
                    limit: Some(100),
                    model_provider: model_provider.clone(),
                    ..Default::default()
                },
            ),
        )
        .await
        .context("Codex model listing timed out")??;
        models.extend(page.data);
        match page.next_cursor {
            Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
            Some(_) => bail!("Codex returned a repeated model-list cursor"),
            None => return Ok(models),
        }
    }
}

fn catalog(models: Vec<Model>, config: Config) -> Result<ModelCatalog> {
    let configured_model = config.model.as_deref().and_then(|id| {
        models
            .iter()
            .find(|model| model.model == id || model.id == id)
    });
    let default_model = if config.model.is_some() {
        configured_model
    } else {
        models
            .iter()
            .find(|model| model.is_default)
            .or_else(|| models.first())
    };
    let default_settings = ModelSettings {
        model: default_model
            .map(|model| model.model.clone())
            .or(config.model),
        reasoning_effort: config
            .model_reasoning_effort
            .map(|effort| effort.0)
            .or_else(|| default_model.map(|model| model.default_reasoning_effort.0.clone())),
    };
    let mut models = models
        .into_iter()
        .map(|model| HarnessModel {
            display_name: if model.display_name.trim().is_empty() {
                model.model.clone()
            } else {
                model.display_name
            },
            id: model.model,
            reasoning_efforts: model
                .supported_reasoning_efforts
                .into_iter()
                .map(|option| ReasoningEffort {
                    effort: option.reasoning_effort.0,
                    description: option.description,
                })
                .collect(),
            default_reasoning_effort: model.default_reasoning_effort.0,
        })
        .collect::<Vec<_>>();
    // A configured custom model can be usable without appearing in the catalog.
    if let Some(id) = &default_settings.model
        && !models.iter().any(|model| model.id == *id)
    {
        models.insert(
            0,
            HarnessModel {
                id: id.clone(),
                display_name: id.clone(),
                reasoning_efforts: Vec::new(),
                default_reasoning_effort: default_settings
                    .reasoning_effort
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            },
        );
    }
    if models.is_empty() {
        bail!("Codex returned no available models");
    }
    Ok(ModelCatalog {
        models,
        default_settings,
    })
}

pub(super) fn apply_settings(params: &mut ThreadStartParams, settings: &ModelSettings) {
    params.model.clone_from(&settings.model);
    if let Some(effort) = &settings.reasoning_effort {
        params.config = Some(serde_json::json!({"model_reasoning_effort": effort}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    #[ignore = "requires an installed and logged-in Codex CLI; reads the model catalog"]
    async fn installed_codex_lists_models_and_supported_efforts() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = list(directory.path()).await.unwrap();
        assert!(!catalog.models.is_empty());
        assert!(catalog.default_settings.model.is_some());
        assert!(
            catalog
                .models
                .iter()
                .all(|model| !model.id.trim().is_empty())
        );
    }

    fn models() -> Vec<Model> {
        serde_json::from_value(json!([
            {
                "id": "first-id", "model": "first-model", "displayName": "First model",
                "isDefault": true, "defaultReasoningEffort": "low",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "low", "description": "Less reasoning"}
                ]
            },
            {
                "id": "second-id", "model": "second-model", "displayName": "Second model",
                "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "medium", "description": "Balanced"},
                    {"reasoningEffort": "high", "description": "More reasoning"}
                ]
            }
        ]))
        .unwrap()
    }

    #[test]
    fn configured_model_and_effort_override_catalog_defaults() {
        let catalog = catalog(
            models(),
            Config {
                model: Some("second-id".to_owned()),
                model_reasoning_effort: Some(codex_codes::ReasoningEffort("high".to_owned())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            catalog.default_settings,
            ModelSettings {
                model: Some("second-model".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[1].display_name, "Second model");
        assert_eq!(
            catalog.models[1]
                .reasoning_efforts
                .iter()
                .map(|option| option.effort.as_str())
                .collect::<Vec<_>>(),
            ["medium", "high"]
        );
    }

    #[test]
    fn unconfigured_selection_uses_catalog_defaults_and_custom_models_are_kept() {
        let default = catalog(models(), Config::default()).unwrap();
        assert_eq!(
            default.default_settings.model.as_deref(),
            Some("first-model")
        );
        assert_eq!(
            default.default_settings.reasoning_effort.as_deref(),
            Some("low")
        );
        let custom = catalog(
            models(),
            Config {
                model: Some("custom-model".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            custom.default_settings.model.as_deref(),
            Some("custom-model")
        );
        assert_eq!(custom.default_settings.reasoning_effort, None);
        assert_eq!(custom.models[0].id, "custom-model");
        assert!(custom.models[0].reasoning_efforts.is_empty());
        assert!(catalog(Vec::new(), Config::default()).is_err());
    }
}
