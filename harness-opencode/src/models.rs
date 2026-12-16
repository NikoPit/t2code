//! Building a [`ModelCatalog`] from the OpenCode provider list.
//!
//! OpenCode spells a model as a provider plus a model id, and it exposes reasoning effort as a
//! per-model `variant`. The catalog therefore reports `provider/model` ids and one
//! [`ReasoningEffort`] per variant. Nothing in the protocol says which variant a model starts with,
//! so no default reasoning effort is reported.

use std::collections::BTreeMap;

use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort};

use crate::protocol::{ModelRef, ProviderCatalog};

/// Builds the model catalog the model picker shows.
pub(crate) fn catalog(catalog: &ProviderCatalog) -> ModelCatalog {
    let mut models = Vec::new();
    for provider in &catalog.providers {
        if provider.id.trim().is_empty() {
            continue;
        }
        for model_id in provider.models.keys() {
            let model = ModelRef {
                provider_id: provider.id.clone(),
                model_id: model_id.clone(),
            };
            models.push(HarnessModel {
                id: model.to_id(),
                display_name: display_name(catalog, &model).unwrap_or_else(|| model.to_id()),
                reasoning_efforts: reasoning_efforts(catalog, &model),
                // The protocol never reports which variant is in use by default.
                default_reasoning_effort: None,
            });
        }
    }

    let default_model = default_model(catalog).map(|model| model.to_id());
    ModelCatalog {
        default_settings: ModelSettings {
            model: default_model.or_else(|| models.first().map(|model| model.id.clone())),
            reasoning_effort: None,
        },
        models,
    }
}

/// The display name of a model, for thread listings.
pub(crate) fn display_name(catalog: &ProviderCatalog, model: &ModelRef) -> Option<String> {
    let provider = catalog
        .providers
        .iter()
        .find(|provider| provider.id == model.provider_id)?;
    let entry = provider.models.get(&model.model_id)?;
    let name = entry.name.trim();
    if !name.is_empty() {
        return Some(name.to_owned());
    }
    let provider_name = provider.name.trim();
    if provider_name.is_empty() {
        return Some(model.to_id());
    }
    Some(format!("{provider_name} / {}", model.model_id))
}

/// The reasoning efforts a model offers, taken from its variant names.
pub(crate) fn reasoning_efforts(
    catalog: &ProviderCatalog,
    model: &ModelRef,
) -> Vec<ReasoningEffort> {
    catalog
        .providers
        .iter()
        .find(|provider| provider.id == model.provider_id)
        .and_then(|provider| provider.models.get(&model.model_id))
        .map(|entry| {
            entry
                .variants
                .keys()
                .filter(|variant| !variant.trim().is_empty())
                .map(|variant| ReasoningEffort {
                    effort: variant.clone(),
                    description: String::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Maps `provider/model` display names to catalog entries, for replaying stored sessions.
pub(crate) fn display_names(catalog: &ProviderCatalog) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for provider in &catalog.providers {
        for model_id in provider.models.keys() {
            let model = ModelRef {
                provider_id: provider.id.clone(),
                model_id: model_id.clone(),
            };
            if let Some(name) = display_name(catalog, &model) {
                names.insert(model.to_id(), name);
            }
        }
    }
    names
}

fn default_model(catalog: &ProviderCatalog) -> Option<ModelRef> {
    catalog.default.iter().find_map(|(provider_id, model_id)| {
        let provider = catalog
            .providers
            .iter()
            .find(|provider| &provider.id == provider_id)?;
        provider.models.get(model_id)?;
        Some(ModelRef {
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
        })
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn catalog_fixture() -> ProviderCatalog {
        serde_json::from_value(json!({
            "providers": [
                {
                    "id": "anthropic",
                    "name": "Anthropic",
                    "models": {
                        "claude-sonnet-4": {
                            "id": "claude-sonnet-4",
                            "name": "Claude Sonnet 4",
                            "variants": {"low": {}, "high": {}}
                        },
                        "claude-haiku": {"id": "claude-haiku", "name": ""}
                    }
                },
                {"id": "openai", "name": "", "models": {"gpt-5": {"id": "gpt-5", "name": "GPT-5"}}}
            ],
            "default": {"openai": "gpt-5"}
        }))
        .unwrap()
    }

    #[test]
    fn reports_provider_qualified_models_with_variants_as_efforts() {
        let catalog = catalog(&catalog_fixture());
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            [
                // Models are grouped per provider in map order.
                "anthropic/claude-haiku",
                "anthropic/claude-sonnet-4",
                "openai/gpt-5",
            ]
        );
        assert_eq!(catalog.models[1].display_name, "Claude Sonnet 4");
        assert_eq!(
            catalog.models[1].reasoning_efforts,
            vec![
                // Variants arrive as a map, so they are reported in name order.
                ReasoningEffort {
                    effort: "high".to_owned(),
                    description: String::new(),
                },
                ReasoningEffort {
                    effort: "low".to_owned(),
                    description: String::new(),
                },
            ]
        );
        // Nothing in the protocol names a default variant.
        assert_eq!(catalog.models[1].default_reasoning_effort, None);
        // A model without a name falls back to "provider / model".
        assert_eq!(catalog.models[0].display_name, "Anthropic / claude-haiku");
        assert_eq!(catalog.models[2].display_name, "GPT-5");
        assert_eq!(
            catalog.default_settings.model.as_deref(),
            Some("openai/gpt-5")
        );
        assert_eq!(catalog.default_settings.reasoning_effort, None);
    }

    #[test]
    fn falls_back_to_the_first_model_when_no_default_is_reported() {
        let mut fixture = catalog_fixture();
        fixture.default.clear();
        let catalog = catalog(&fixture);
        assert_eq!(
            catalog.default_settings.model.as_deref(),
            Some("anthropic/claude-haiku")
        );
    }

    #[test]
    fn resolves_display_names_for_thread_listings() {
        let names = display_names(&catalog_fixture());
        assert_eq!(
            names.get("anthropic/claude-sonnet-4").map(String::as_str),
            Some("Claude Sonnet 4")
        );
        assert_eq!(names.get("missing/model"), None);
    }
}
