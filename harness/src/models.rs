#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSettings {
    /// Omission keeps the harness's configured or saved model.
    pub model: Option<String>,
    /// Omission keeps the harness's configured or saved reasoning level.
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningLevel {
    pub id: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessModel {
    /// The identifier sent to the harness, separate from the display name.
    pub id: String,
    pub name: String,
    pub description: String,
    pub reasoning_levels: Vec<ReasoningLevel>,
    pub default_reasoning_level: Option<String>,
    pub is_default: bool,
}

impl HarnessModel {
    pub fn settings(&self, reasoning_level: Option<&str>) -> anyhow::Result<ModelSettings> {
        let effort = reasoning_level
            .map(str::to_owned)
            .or_else(|| self.default_reasoning_level.clone())
            .or_else(|| self.reasoning_levels.first().map(|level| level.id.clone()));
        if let Some(effort) = &effort {
            anyhow::ensure!(
                self.reasoning_levels
                    .iter()
                    .any(|level| &level.id == effort)
                    || (self.reasoning_levels.is_empty()
                        && self.default_reasoning_level.as_ref() == Some(effort)),
                "{} does not support reasoning level {effort}",
                self.name
            );
        }
        Ok(ModelSettings {
            model: Some(self.id.clone()),
            reasoning_effort: effort,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    pub models: Vec<HarnessModel>,
    pub defaults: ModelSettings,
}
