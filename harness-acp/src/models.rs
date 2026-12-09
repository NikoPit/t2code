use std::collections::HashMap;

use agent_client_protocol::{
    Agent,
    v1::{
        ConnectionTo,
        schema::{
            Meta, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
            SessionConfigSelect, SessionConfigSelectOption, SessionConfigSelectOptions, SessionId,
            SetSessionConfigOptionRequest,
        },
    },
};
use anyhow::{Context, Result};
use serde_json::Value;
use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort};
use tokio::time::timeout;

use crate::connection::REQUEST_TIMEOUT;

/// Builds a `ModelCatalog` from ACP session configuration options.
pub(crate) fn catalog_from_config_options(options: &[SessionConfigOption]) -> ModelCatalog {
    let model_select = find_select_option(options, is_model_option);
    let thought_select = find_select_option(options, is_thought_level_option);

    let default_effort = thought_select
        .map(|select| select.current_value.to_string())
        .filter(|value| !value.trim().is_empty());
    let reasoning_efforts = thought_select
        .map(flatten_select_options)
        .unwrap_or_default()
        .into_iter()
        .map(|option| ReasoningEffort {
            effort: option.value.to_string(),
            description: option.description.clone().unwrap_or_default(),
        })
        .collect::<Vec<_>>();

    let Some(model_select) = model_select else {
        return ModelCatalog {
            models: Vec::new(),
            default_settings: ModelSettings {
                model: None,
                reasoning_effort: default_effort,
            },
        };
    };

    let current_model = model_select.current_value.to_string();
    let default_model = (!current_model.trim().is_empty()).then_some(current_model);
    let default_reasoning_effort = default_effort
        .clone()
        .unwrap_or_else(|| "default".to_owned());

    let mut models = flatten_select_options(model_select)
        .into_iter()
        .map(|option| {
            let id = option.value.to_string();
            let display_name = if option.name.trim().is_empty() {
                id.clone()
            } else {
                option.name.clone()
            };
            HarnessModel {
                id,
                display_name,
                reasoning_efforts: reasoning_efforts.clone(),
                default_reasoning_effort: default_reasoning_effort.clone(),
            }
        })
        .collect::<Vec<_>>();

    if let Some(id) = &default_model
        && !models.iter().any(|model| model.id == *id)
    {
        models.insert(
            0,
            HarnessModel {
                id: id.clone(),
                display_name: id.clone(),
                reasoning_efforts,
                default_reasoning_effort,
            },
        );
    }

    ModelCatalog {
        models,
        default_settings: ModelSettings {
            model: default_model,
            reasoning_effort: default_effort,
        },
    }
}

/// Extracts the active display model name and reasoning effort from config options.
pub(crate) fn active_thread_model_info(
    options: &[SessionConfigOption],
    fallback: &ModelSettings,
) -> (String, String) {
    let model = find_select_option(options, is_model_option)
        .and_then(|select| {
            let current = select.current_value.to_string();
            if current.trim().is_empty() {
                return None;
            }
            flatten_select_options(select)
                .into_iter()
                .find(|option| option.value == select.current_value)
                .map(|option| {
                    if option.name.trim().is_empty() {
                        current.clone()
                    } else {
                        option.name.clone()
                    }
                })
                .or(Some(current))
        })
        .or_else(|| {
            fallback
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
        })
        .unwrap_or_else(|| "unknown".to_owned());

    let reasoning_effort = find_select_option(options, is_thought_level_option)
        .map(|select| select.current_value.to_string())
        .filter(|effort| !effort.trim().is_empty())
        .or_else(|| {
            fallback
                .reasoning_effort
                .clone()
                .filter(|effort| !effort.trim().is_empty())
        })
        .unwrap_or_else(|| "default".to_owned());

    (model, reasoning_effort)
}

/// Applies requested model and reasoning effort settings to an active ACP session.
pub(crate) async fn apply_model_settings(
    connection: &ConnectionTo<Agent>,
    session_id: &SessionId,
    mut options: Vec<SessionConfigOption>,
    settings: &ModelSettings,
) -> Result<Vec<SessionConfigOption>> {
    if let Some(desired_model) = settings
        .model
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        && let Some((config_id, current)) = find_select_id_and_current(&options, is_model_option)
        && current != desired_model
    {
        let response = timeout(
            REQUEST_TIMEOUT,
            connection
                .send_request(SetSessionConfigOptionRequest::new(
                    session_id.clone(),
                    config_id,
                    desired_model,
                ))
                .block_task(),
        )
        .await
        .context("ACP model selection timed out")??;
        options = response.config_options;
    }

    if let Some(desired_effort) = settings
        .reasoning_effort
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        && let Some((config_id, current, supported)) =
            find_select_id_current_and_support(&options, is_thought_level_option, desired_effort)
        && current != desired_effort
        && supported
    {
        let response = timeout(
            REQUEST_TIMEOUT,
            connection
                .send_request(SetSessionConfigOptionRequest::new(
                    session_id.clone(),
                    config_id,
                    desired_effort,
                ))
                .block_task(),
        )
        .await
        .context("ACP reasoning effort selection timed out")??;
        options = response.config_options;
    }

    Ok(options)
}

/// Applies static session config overrides configured on `AcpHarness`.
pub(crate) async fn apply_session_config_overrides(
    connection: &ConnectionTo<Agent>,
    session_id: &SessionId,
    mut options: Vec<SessionConfigOption>,
    overrides: &[(String, String)],
) -> Result<Vec<SessionConfigOption>> {
    for (config_id, desired_value) in overrides {
        let Some((id, current, supported)) = options
            .iter()
            .find(|option| option.id.0.as_ref() == config_id.as_str())
            .and_then(|option| match &option.kind {
                SessionConfigKind::Select(select) => {
                    let choices = flatten_select_options(select);
                    let supported = choices.is_empty()
                        || choices
                            .iter()
                            .any(|choice| choice.value.0.as_ref() == desired_value.as_str());
                    Some((
                        option.id.clone(),
                        select.current_value.to_string(),
                        supported,
                    ))
                }
                _ => None,
            })
        else {
            continue;
        };

        if current != *desired_value && supported {
            let response = timeout(
                REQUEST_TIMEOUT,
                connection
                    .send_request(SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        id,
                        desired_value.as_str(),
                    ))
                    .block_task(),
            )
            .await
            .with_context(|| format!("ACP session option '{config_id}' update timed out"))??;
            options = response.config_options;
        }
    }
    Ok(options)
}

/// Builds a map from model value IDs to their display names from ACP config options.
pub(crate) fn model_display_names(options: &[SessionConfigOption]) -> HashMap<String, String> {
    let Some(select) = find_select_option(options, is_model_option) else {
        return HashMap::new();
    };
    flatten_select_options(select)
        .into_iter()
        .filter(|option| !option.name.trim().is_empty())
        .map(|option| (option.value.to_string(), option.name.clone()))
        .collect()
}

/// Extracts optional model and reasoning effort hints from ACP session `_meta`.
pub(crate) fn meta_model_info(
    meta: Option<&Meta>,
    display_names: &HashMap<String, String>,
) -> (Option<String>, Option<String>) {
    let Some(meta) = meta else {
        return (None, None);
    };
    let model = ["model", "modelId", "model_id"]
        .into_iter()
        .find_map(|key| meta.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|id| {
            display_names
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.to_owned())
        });
    let effort = [
        "reasoningEffort",
        "reasoning_effort",
        "thoughtLevel",
        "thought_level",
    ]
    .into_iter()
    .find_map(|key| meta.get(key).and_then(Value::as_str))
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(str::to_owned);
    (model, effort)
}

fn is_model_option(option: &SessionConfigOption) -> bool {
    matches!(option.category, Some(SessionConfigOptionCategory::Model))
        || option.id.0.as_ref().eq_ignore_ascii_case("model")
}

fn is_thought_level_option(option: &SessionConfigOption) -> bool {
    matches!(
        option.category,
        Some(SessionConfigOptionCategory::ThoughtLevel)
    ) || matches!(
        option.id.0.to_ascii_lowercase().as_str(),
        "reasoning_effort" | "thought_level" | "reasoning" | "thinking"
    )
}

fn find_select_option(
    options: &[SessionConfigOption],
    predicate: fn(&SessionConfigOption) -> bool,
) -> Option<&SessionConfigSelect> {
    options
        .iter()
        .find(|option| predicate(option))
        .and_then(|option| match &option.kind {
            SessionConfigKind::Select(select) => Some(select),
            _ => None,
        })
}

fn find_select_id_and_current(
    options: &[SessionConfigOption],
    predicate: fn(&SessionConfigOption) -> bool,
) -> Option<(agent_client_protocol::v1::schema::SessionConfigId, String)> {
    options
        .iter()
        .find(|option| predicate(option))
        .and_then(|option| match &option.kind {
            SessionConfigKind::Select(select) => {
                Some((option.id.clone(), select.current_value.to_string()))
            }
            _ => None,
        })
}

fn find_select_id_current_and_support(
    options: &[SessionConfigOption],
    predicate: fn(&SessionConfigOption) -> bool,
    desired: &str,
) -> Option<(
    agent_client_protocol::v1::schema::SessionConfigId,
    String,
    bool,
)> {
    options
        .iter()
        .find(|option| predicate(option))
        .and_then(|option| match &option.kind {
            SessionConfigKind::Select(select) => {
                let choices = flatten_select_options(select);
                let supported = choices.is_empty()
                    || choices
                        .iter()
                        .any(|choice| choice.value.0.as_ref() == desired);
                Some((
                    option.id.clone(),
                    select.current_value.to_string(),
                    supported,
                ))
            }
            _ => None,
        })
}

fn flatten_select_options(select: &SessionConfigSelect) -> Vec<&SessionConfigSelectOption> {
    match &select.options {
        SessionConfigSelectOptions::Ungrouped(items) => items.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_grouped_and_ungrouped_config_options_to_model_catalog() {
        let options: Vec<SessionConfigOption> = serde_json::from_value(json!([
            {
                "id": "llm",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "model-b",
                "options": [
                    {
                        "group": "default",
                        "name": "Default",
                        "options": [
                            {"value": "model-a", "name": "Model A"},
                            {"value": "model-b", "name": "Model B"}
                        ]
                    }
                ]
            },
            {
                "id": "thinking",
                "name": "Reasoning",
                "category": "thought_level",
                "type": "select",
                "currentValue": "high",
                "options": [
                    {"value": "low", "name": "Low", "description": "Fast responses"},
                    {"value": "high", "name": "High", "description": "Deeper analysis"}
                ]
            }
        ]))
        .unwrap();

        let catalog = catalog_from_config_options(&options);
        assert_eq!(
            catalog.default_settings,
            ModelSettings {
                model: Some("model-b".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].id, "model-a");
        assert_eq!(catalog.models[0].display_name, "Model A");
        assert_eq!(catalog.models[1].id, "model-b");
        assert_eq!(catalog.models[1].display_name, "Model B");
        assert_eq!(catalog.models[1].default_reasoning_effort, "high");
        assert_eq!(
            catalog.models[1].reasoning_efforts,
            vec![
                ReasoningEffort {
                    effort: "low".to_owned(),
                    description: "Fast responses".to_owned(),
                },
                ReasoningEffort {
                    effort: "high".to_owned(),
                    description: "Deeper analysis".to_owned(),
                },
            ]
        );

        let (model, effort) = active_thread_model_info(&options, &ModelSettings::default());
        assert_eq!(model, "Model B");
        assert_eq!(effort, "high");
    }

    #[test]
    fn preserves_custom_current_model_outside_option_list() {
        let options: Vec<SessionConfigOption> = serde_json::from_value(json!([
            {
                "id": "model",
                "name": "Model",
                "type": "select",
                "currentValue": "custom-model",
                "options": [
                    {"value": "standard", "name": "Standard"}
                ]
            }
        ]))
        .unwrap();

        let catalog = catalog_from_config_options(&options);
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].id, "custom-model");
        assert_eq!(catalog.models[0].display_name, "custom-model");
        assert_eq!(catalog.models[0].default_reasoning_effort, "default");
        assert_eq!(
            catalog.default_settings.model.as_deref(),
            Some("custom-model")
        );
    }

    #[test]
    fn handles_missing_model_option_gracefully() {
        let catalog = catalog_from_config_options(&[]);
        assert!(catalog.models.is_empty());
        assert_eq!(catalog.default_settings, ModelSettings::default());
    }

    #[test]
    fn matches_reasoning_effort_even_under_model_config_category() {
        let options: Vec<SessionConfigOption> = serde_json::from_value(json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gpt-5",
                "options": [{"value": "gpt-5", "name": "GPT-5"}]
            },
            {
                "id": "reasoning_effort",
                "name": "Reasoning Effort",
                "category": "model_config",
                "type": "select",
                "currentValue": "medium",
                "options": [{"value": "medium", "name": "Medium"}]
            }
        ]))
        .unwrap();

        let (model, effort) = active_thread_model_info(&options, &ModelSettings::default());
        assert_eq!(model, "GPT-5");
        assert_eq!(effort, "medium");
    }
}
