use anyhow::{Context, Result};
use t2code_harness::{HarnessModel, ModelSettings};

use crate::{App, conversation::SessionId};

impl App {
    pub fn new_thread_settings(&self) -> &ModelSettings {
        &self.new_thread_settings
    }

    pub fn set_new_thread_settings(&mut self, settings: ModelSettings) {
        self.new_thread_settings = settings;
    }

    /// Changes the next turn's settings without changing an active run.
    pub fn select_thread_model(
        &mut self,
        session_id: SessionId,
        model: &HarnessModel,
        reasoning_level: Option<&str>,
    ) -> Result<()> {
        let settings = model.settings(reasoning_level)?;
        let session = self
            .conversation
            .session_mut(session_id)
            .context("The conversation is no longer open")?;
        session.settings = settings;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use t2code_harness::{
        RunEvent, RunOutcome,
        test_support::{TestHarness, test_model},
    };

    #[tokio::test]
    async fn drafts_snapshot_defaults_and_thread_changes_apply_to_subsequent_turns() {
        let harness = TestHarness::default();
        let first_model = test_model();
        let second_model = HarnessModel {
            id: "model-2".to_owned(),
            ..test_model()
        };
        let first_settings = first_model.settings(Some("high")).unwrap();
        let second_settings = second_model.settings(Some("low")).unwrap();
        let mut app = App::new(std::env::temp_dir());
        app.set_new_thread_settings(first_settings.clone());
        app.create_thread_draft();
        let session_id = app.conversation().focused_id().unwrap();
        app.set_new_thread_settings(second_settings.clone());
        assert!(
            app.submit_prompt("first message".to_owned(), &harness)
                .await
        );
        let update = app.next_run_event().await.unwrap();
        app.apply_session_run_update(update.session_id, update.event);
        app.select_thread_model(session_id, &second_model, Some("low"))
            .unwrap();
        assert_eq!(
            &*harness.started_settings.lock().unwrap(),
            std::slice::from_ref(&first_settings)
        );
        assert!(
            app.select_thread_model(session_id, &second_model, Some("unsupported"))
                .is_err()
        );
        assert_eq!(
            app.conversation().session(session_id).unwrap().settings,
            second_settings
        );

        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(app.submit_prompt("next message".to_owned(), &harness).await);
        assert_eq!(
            &*harness.started_settings.lock().unwrap(),
            &[first_settings, second_settings.clone()]
        );
        assert_eq!(app.new_thread_settings(), &second_settings);
        assert_eq!(
            &*harness.started_threads.lock().unwrap(),
            &[None, Some("thread-1".to_owned())]
        );
    }
}
