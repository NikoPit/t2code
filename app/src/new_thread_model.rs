use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use t2code_harness::{HarnessId, ModelSettings};

use crate::json_store;

const NEW_THREAD_MODEL_LABEL: &str = "new thread model settings";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredNewThreadModel {
    #[serde(default)]
    harness_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

/// Stores the selected harness and model settings for new threads, with optional file persistence.
#[derive(Default)]
pub(crate) struct NewThreadModelStore {
    harness_id: Option<HarnessId>,
    settings: ModelSettings,
    storage_path: Option<PathBuf>,
}

impl NewThreadModelStore {
    pub(crate) fn harness_id(&self) -> Option<&HarnessId> {
        self.harness_id.as_ref()
    }

    pub(crate) fn settings(&self) -> &ModelSettings {
        &self.settings
    }

    pub(crate) fn set_harness(&mut self, harness_id: Option<HarnessId>) {
        self.harness_id = harness_id;
    }

    pub(crate) fn set_settings(&mut self, settings: ModelSettings) {
        self.settings = settings;
    }

    pub(crate) fn load(&mut self, path: PathBuf) -> Result<()> {
        let stored: StoredNewThreadModel = json_store::read_json(&path, NEW_THREAD_MODEL_LABEL)?;
        self.harness_id = stored
            .harness_id
            .filter(|id| !id.is_empty())
            .map(HarnessId::from);
        self.settings = ModelSettings {
            model: stored.model.filter(|model| !model.is_empty()),
            reasoning_effort: stored
                .reasoning_effort
                .filter(|effort| !effort.is_empty() && effort != "default"),
        };
        self.storage_path = Some(path);
        Ok(())
    }

    pub(crate) fn save(
        &mut self,
        harness_id: Option<HarnessId>,
        settings: ModelSettings,
    ) -> Result<()> {
        self.harness_id = harness_id.filter(|id| !id.is_empty());
        self.settings = settings;
        let Some(path) = &self.storage_path else {
            return Ok(());
        };
        let next = StoredNewThreadModel {
            harness_id: self.harness_id.as_ref().map(|id| id.as_str().to_owned()),
            model: self.settings.model.clone(),
            reasoning_effort: self.settings.reasoning_effort.clone(),
        };
        json_store::update_json::<StoredNewThreadModel>(path, NEW_THREAD_MODEL_LABEL, |state| {
            *state = next;
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn selected_model_persists_across_instances() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/new-thread-model.json");

        let mut first = NewThreadModelStore::default();
        first.load(path.clone()).unwrap();
        assert_eq!(first.harness_id(), None);
        assert_eq!(*first.settings(), ModelSettings::default());

        let settings = ModelSettings {
            model: Some("gemini-3-pro".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        };
        first
            .save(Some(HarnessId::from("antigravity")), settings.clone())
            .unwrap();

        let mut second = NewThreadModelStore::default();
        second.load(path).unwrap();
        assert_eq!(
            second.harness_id().map(HarnessId::as_str),
            Some("antigravity")
        );
        assert_eq!(*second.settings(), settings);
    }

    #[test]
    fn failed_saves_update_in_memory_selection_and_preserve_invalid_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new-thread-model.json");

        let mut store = NewThreadModelStore::default();
        store.load(path.clone()).unwrap();
        fs::write(&path, "invalid JSON").unwrap();

        let settings = ModelSettings {
            model: Some("gpt-5".to_owned()),
            reasoning_effort: None,
        };
        assert!(
            store
                .save(Some(HarnessId::from("codex")), settings.clone())
                .is_err()
        );
        assert_eq!(store.harness_id().map(HarnessId::as_str), Some("codex"));
        assert_eq!(*store.settings(), settings);
        assert_eq!(fs::read_to_string(&path).unwrap(), "invalid JSON");
        assert!(store.load(path).is_err());
    }

    #[test]
    fn in_memory_setters_do_not_write_to_disk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new-thread-model.json");

        let mut store = NewThreadModelStore::default();
        store.load(path.clone()).unwrap();
        store.set_harness(Some(HarnessId::from("codex")));
        store.set_settings(ModelSettings {
            model: Some("gpt-5".to_owned()),
            reasoning_effort: Some("low".to_owned()),
        });
        assert!(!path.exists());
    }
}
