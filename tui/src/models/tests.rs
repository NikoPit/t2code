use super::*;
use crate::{
    Screen,
    test_support::{dispatch, key},
};
use ratatui::{Terminal, backend::TestBackend};
use t2code_harness::{
    RunEvent, RunOutcome,
    test_support::{TestHarness, test_model, test_thread},
};

fn catalog() -> ModelCatalog {
    let first = test_model();
    let second = HarnessModel {
        id: "model-2".to_owned(),
        name: "Model Two".to_owned(),
        is_default: false,
        ..test_model()
    };
    ModelCatalog {
        defaults: first.settings(Some("low")).unwrap(),
        models: vec![first, second],
    }
}

fn ui_with_catalog() -> Tui {
    let mut ui = Tui::new(std::env::temp_dir(), "Test");
    ui.apply_model_catalog_result(std::env::temp_dir(), Ok(catalog()));
    ui.app.set_thread_status(None);
    ui
}

fn render(ui: &Tui, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| crate::draw(frame, ui)).unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[tokio::test]
async fn menu_search_and_reasoning_selection_set_the_next_drafts_settings() {
    let harness = TestHarness::default();
    let mut ui = ui_with_catalog();
    let original = ui.app.new_thread_settings().clone();
    let footer = render(&ui, 100, 20);
    assert!(footer.contains("New threads: Test · Model One · low"));
    dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
    dispatch(&mut ui, Event::Paste("TEST two".to_owned()), &harness).await;
    let popup = render(&ui, 100, 20);
    assert!(popup.contains("Test · Model Two"));
    assert!(!popup.contains("Test · Model One [current]"));
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(ui.app.new_thread_settings(), &original);
    assert!(render(&ui, 100, 20).contains("Reasoning level"));
    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert!(ui.models.picker.is_none());
    assert!(render(&ui, 100, 20).contains("New threads: Test · Model Two · high"));
    dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
    let snapshot = ui
        .app
        .conversation()
        .focused_session()
        .unwrap()
        .settings
        .clone();
    ui.apply_model_catalog_result(std::env::temp_dir(), Ok(catalog()));
    assert_eq!(ui.app.new_thread_settings(), &snapshot);
    dispatch(&mut ui, Event::Paste("hello".to_owned()), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(
        &*harness.started_settings.lock().unwrap(),
        &[ModelSettings {
            model: Some("model-2".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        }]
    );
}

#[tokio::test]
async fn typing_in_the_popup_never_triggers_thread_shortcuts_and_cancel_keeps_defaults() {
    let harness = TestHarness::default();
    let mut ui = ui_with_catalog();
    let original = ui.app.new_thread_settings().clone();
    dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
    for character in "qndm".chars() {
        dispatch(&mut ui, key(KeyCode::Char(character)), &harness).await;
    }
    assert!(ui.models.picker.is_some());
    assert_eq!(ui.screen, Screen::Threads);
    assert!(render(&ui, 100, 20).contains("No matching models"));
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert_eq!(ui.app.new_thread_settings(), &original);
    assert!(harness.create_requests.lock().unwrap().is_empty());
    assert!(harness.deleted_threads.lock().unwrap().is_empty());

    dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert!(ui.models.picker.as_ref().unwrap().reasoning.is_none());
    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert!(ui.models.picker.is_none());
    assert_eq!(ui.app.new_thread_settings(), &original);
}

#[tokio::test]
async fn slash_model_changes_only_the_selected_threads_subsequent_turns() {
    let harness = TestHarness::default();
    let mut ui = ui_with_catalog();
    let defaults = ui.app.new_thread_settings().clone();
    ui.app.open_loaded_thread(test_thread(), Vec::new());
    ui.open_conversation();
    dispatch(&mut ui, Event::Paste("first prompt".to_owned()), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    dispatch(&mut ui, Event::Paste("/model".to_owned()), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert!(ui.models.picker.is_some());
    dispatch(&mut ui, Event::Paste("two".to_owned()), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(ui.app.new_thread_settings(), &defaults);
    assert_eq!(harness.started_settings.lock().unwrap().len(), 1);
    assert_eq!(&*harness.started_prompts.lock().unwrap(), &["first prompt"]);
    ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Succeeded)));
    dispatch(&mut ui, Event::Paste("second prompt".to_owned()), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(
        harness.started_settings.lock().unwrap()[1],
        ModelSettings {
            model: Some("model-2".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        }
    );
    assert_eq!(
        &*harness.started_threads.lock().unwrap(),
        &[Some("thread-1".to_owned()), Some("thread-1".to_owned())]
    );
}

#[tokio::test]
async fn loading_failure_can_retry_and_models_without_reasoning_skip_the_second_step() {
    let harness = TestHarness::default();
    let mut ui = Tui::new(std::env::temp_dir(), "Test");
    dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
    assert!(render(&ui, 100, 20).contains("Loading models"));
    ui.apply_model_catalog_result(std::env::temp_dir(), Err(anyhow::anyhow!("offline")));
    assert!(render(&ui, 100, 20).contains("offline"));
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(ui.models.request, Some(std::env::temp_dir()));
    let mut no_reasoning = test_model();
    no_reasoning.reasoning_levels.clear();
    no_reasoning.default_reasoning_level = Some("none".to_owned());
    ui.apply_model_catalog_result(
        std::env::temp_dir(),
        Ok(ModelCatalog {
            models: vec![no_reasoning],
            defaults: ModelSettings::default(),
        }),
    );
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert!(ui.models.picker.is_none());
    assert_eq!(
        ui.app.new_thread_settings().reasoning_effort.as_deref(),
        Some("none")
    );
}

#[tokio::test]
async fn thread_models_use_the_threads_directory_and_popup_fits_small_terminals() {
    let harness = TestHarness::default();
    let mut ui = ui_with_catalog();
    let thread_directory = PathBuf::from("/workspace/other-project");
    ui.app.open_loaded_thread(
        t2code_harness::HarnessThread {
            working_dir: Some(thread_directory.clone()),
            ..test_thread()
        },
        Vec::new(),
    );
    ui.open_conversation();
    dispatch(&mut ui, Event::Paste("/model".to_owned()), &harness).await;
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(ui.models.request, Some(thread_directory.clone()));
    ui.apply_model_catalog_result(thread_directory, Ok(catalog()));
    for (width, height) in [(1, 1), (12, 4), (60, 16)] {
        render(&ui, width, height);
    }
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    for (width, height) in [(1, 1), (12, 4), (60, 16)] {
        render(&ui, width, height);
    }
    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert_eq!(ui.screen, Screen::Conversation);
    assert!(harness.started_prompts.lock().unwrap().is_empty());
}
