use agent_client_protocol::{
    Agent,
    v1::ConnectionTo,
    v1::schema::{
        SessionConfigKind, SessionConfigOptionCategory, SessionConfigOptionValue,
        SetSessionConfigOptionRequest,
    },
};
use anyhow::Result;
use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort};

pub(super) fn defaults(settings: &ModelSettings) -> (String, String) {
    (
        settings
            .model
            .clone()
            .unwrap_or_else(|| "unknown".to_owned()),
        settings
            .reasoning_effort
            .clone()
            .unwrap_or_else(|| "default".to_owned()),
    )
}

pub(super) fn initial_config_options(
    settings: &ModelSettings,
) -> Vec<agent_client_protocol::v1::schema::InitialSessionConfigOption> {
    use agent_client_protocol::v1::schema::InitialSessionConfigOption;
    let mut options = Vec::new();
    if let Some(model) = &settings.model {
        options.push(InitialSessionConfigOption::new(
            "model",
            SessionConfigOptionValue::from(model.as_str()),
        ));
    }
    if let Some(effort) = &settings.reasoning_effort {
        options.push(InitialSessionConfigOption::new(
            "reasoning_effort",
            SessionConfigOptionValue::from(effort.as_str()),
        ));
    }
    options
}

pub(super) async fn apply_session_settings(
    connection: &ConnectionTo<Agent>,
    session_id: agent_client_protocol::v1::schema::SessionId,
    options: Vec<agent_client_protocol::v1::schema::SessionConfigOption>,
    settings: &ModelSettings,
) -> Result<()> {
    let model_id = options.iter().find_map(|option| {
        (matches!(option.category, Some(SessionConfigOptionCategory::Model))
            || option.id.to_string() == "model")
            .then(|| option.id.clone())
    });
    let effort_id = options.iter().find_map(|option| {
        (matches!(
            option.category,
            Some(SessionConfigOptionCategory::ThoughtLevel)
        ) || option.id.to_string().contains("reason"))
        .then(|| option.id.clone())
    });
    if let (Some(model), Some(config_id)) = (&settings.model, model_id) {
        connection
            .send_request_to(
                Agent,
                SetSessionConfigOptionRequest::new(
                    session_id.clone(),
                    config_id,
                    SessionConfigOptionValue::from(model.as_str()),
                ),
            )
            .block_task()
            .await?;
    }
    if let (Some(effort), Some(config_id)) = (&settings.reasoning_effort, effort_id) {
        connection
            .send_request_to(
                Agent,
                SetSessionConfigOptionRequest::new(
                    session_id,
                    config_id,
                    SessionConfigOptionValue::from(effort.as_str()),
                ),
            )
            .block_task()
            .await?;
    }
    Ok(())
}

pub(super) fn model_catalog(
    options: Vec<agent_client_protocol::v1::schema::SessionConfigOption>,
) -> ModelCatalog {
    let mut models = Vec::new();
    let mut default_settings = ModelSettings::default();
    for option in options {
        if let SessionConfigKind::Select(select) = option.kind {
            let id = option.id.to_string();
            let category = option.category;
            let values = match select.options {
                agent_client_protocol::v1::schema::SessionConfigSelectOptions::Ungrouped(
                    options,
                ) => options,
                agent_client_protocol::v1::schema::SessionConfigSelectOptions::Grouped(groups) => {
                    groups.into_iter().flat_map(|group| group.options).collect()
                }
                _ => Vec::new(),
            }
            .into_iter()
            .map(|item| (item.value.to_string(), item.name))
            .collect::<Vec<_>>();
            if matches!(category, Some(SessionConfigOptionCategory::Model)) || id == "model" {
                default_settings.model = Some(select.current_value.to_string());
                models.extend(values.into_iter().map(|(value, name)| HarnessModel {
                    id: value,
                    display_name: name,
                    reasoning_efforts: Vec::new(),
                    default_reasoning_effort: "default".to_owned(),
                }));
            } else if matches!(category, Some(SessionConfigOptionCategory::ThoughtLevel))
                || id.contains("reason")
            {
                default_settings.reasoning_effort = Some(select.current_value.to_string());
                let efforts = values
                    .into_iter()
                    .map(|(effort, description)| ReasoningEffort {
                        effort,
                        description,
                    })
                    .collect::<Vec<_>>();
                for model in &mut models {
                    model.reasoning_efforts = efforts.clone();
                    model.default_reasoning_effort = default_settings
                        .reasoning_effort
                        .clone()
                        .unwrap_or_default();
                }
            }
        }
    }
    ModelCatalog {
        models,
        default_settings,
    }
}
