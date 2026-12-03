use crossterm::event::{Event, KeyCode, MouseEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
};
use t2code_app::App;
use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort};

use crate::wrapping::truncate_with_ellipsis;

enum Stage {
    Models { selected: usize },
    Efforts { model: usize, selected: usize },
}

#[derive(Default)]
pub(crate) struct ModelPickerView {
    models: Vec<HarnessModel>,
    stage: Option<Stage>,
    pub(crate) loading: bool,
    error: Option<String>,
    pub(crate) refresh_requested: bool,
}

impl ModelPickerView {
    pub(crate) fn is_open(&self) -> bool {
        self.stage.is_some()
    }

    pub(crate) fn request_refresh(&mut self) {
        self.loading = true;
        self.error = None;
        self.refresh_requested = true;
    }

    pub(super) fn open(&mut self, settings: &ModelSettings) {
        self.stage = Some(Stage::Models {
            selected: self.model_index(settings),
        });
        if self.models.is_empty() && !self.loading {
            self.request_refresh();
        }
    }

    pub(crate) fn apply_catalog(&mut self, result: anyhow::Result<ModelCatalog>, app: &mut App) {
        self.loading = false;
        match result {
            Ok(catalog) if !catalog.models.is_empty() => {
                self.models = catalog.models;
                self.error = None;
                if app.new_thread_settings().model.is_none() {
                    app.set_new_thread_settings(catalog.default_settings);
                }
                if self.is_open() {
                    self.stage = Some(Stage::Models {
                        selected: self.model_index(app.new_thread_settings()),
                    });
                }
            }
            Ok(_) => self.error = Some("No models available".to_owned()),
            Err(error) => self.error = Some(format!("Could not load models: {error:#}")),
        }
    }

    fn model_index(&self, settings: &ModelSettings) -> usize {
        self.models
            .iter()
            .position(|model| Some(&model.id) == settings.model.as_ref())
            .unwrap_or(0)
    }

    fn efforts(&self, model: usize) -> Vec<ReasoningEffort> {
        let model = &self.models[model];
        if model.reasoning_efforts.is_empty() {
            vec![ReasoningEffort {
                effort: model.default_reasoning_effort.clone(),
                description: String::new(),
            }]
        } else {
            model.reasoning_efforts.clone()
        }
    }

    pub(super) fn handle_event(&mut self, event: Event, app: &mut App) {
        let code = match event {
            Event::Key(key) if key.modifiers.is_empty() => key.code,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => return,
            },
            _ => return,
        };
        if code == KeyCode::Esc {
            self.stage = match self.stage {
                Some(Stage::Efforts { model, .. }) => Some(Stage::Models { selected: model }),
                _ => None,
            };
            return;
        }
        if self.error.is_some() && code == KeyCode::Char('r') {
            self.request_refresh();
            return;
        }
        if self.loading || self.models.is_empty() {
            return;
        }
        let count = match self.stage {
            Some(Stage::Models { .. }) => self.models.len(),
            Some(Stage::Efforts { model, .. }) => self.efforts(model).len(),
            None => return,
        };
        let selected = match self.stage.as_mut().expect("picker is open") {
            Stage::Models { selected } | Stage::Efforts { selected, .. } => selected,
        };
        match code {
            KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *selected = (*selected + 1).min(count - 1),
            KeyCode::Home => *selected = 0,
            KeyCode::End => *selected = count - 1,
            KeyCode::Enter => match self.stage {
                Some(Stage::Models { selected: model }) => {
                    let current = app.new_thread_settings();
                    let effort = if Some(&self.models[model].id) == current.model.as_ref() {
                        current
                            .reasoning_effort
                            .as_deref()
                            .unwrap_or(&self.models[model].default_reasoning_effort)
                    } else {
                        &self.models[model].default_reasoning_effort
                    };
                    let selected = self
                        .efforts(model)
                        .iter()
                        .position(|option| option.effort == effort)
                        .unwrap_or(0);
                    self.stage = Some(Stage::Efforts { model, selected });
                }
                Some(Stage::Efforts { model, selected }) => {
                    let effort = self.efforts(model)[selected].effort.clone();
                    app.set_new_thread_settings(ModelSettings {
                        model: Some(self.models[model].id.clone()),
                        reasoning_effort: (effort != "default").then_some(effort),
                    });
                    self.stage = None;
                }
                None => {}
            },
            _ => {}
        }
    }

    pub(super) fn footer(&self, settings: &ModelSettings, harness_name: &str) -> Line<'static> {
        let label = if self.loading {
            format!("{harness_name} loading models")
        } else {
            let model = self
                .models
                .iter()
                .find(|model| Some(&model.id) == settings.model.as_ref())
                .map(|model| model.display_name.as_str())
                .or(settings.model.as_deref())
                .unwrap_or("default");
            let effort = settings.reasoning_effort.as_deref().unwrap_or("default");
            format!("{harness_name} {model} {effort}")
        };
        let muted = Style::default().fg(Color::DarkGray);
        Line::from(vec![
            Span::styled(
                label,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" [", muted),
            Span::styled("m", muted.add_modifier(Modifier::BOLD)),
            Span::styled("]", muted),
        ])
    }

    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, harness_name: &str) {
        let Some(stage) = &self.stage else { return };
        let (title, items, selected) = match *stage {
            Stage::Models { selected } => (
                "Choose a model".to_owned(),
                self.models
                    .iter()
                    .map(|model| ListItem::new(format!("{harness_name} {}", model.display_name)))
                    .collect::<Vec<_>>(),
                selected,
            ),
            Stage::Efforts { model, selected } => (
                format!(
                    "{harness_name} {} · reasoning effort",
                    self.models[model].display_name
                ),
                self.efforts(model)
                    .into_iter()
                    .map(|option| {
                        let label = if option.description.is_empty() {
                            option.effort
                        } else {
                            format!("{}  {}", option.effort, option.description)
                        };
                        ListItem::new(label)
                    })
                    .collect(),
                selected,
            ),
        };
        let area = frame.area();
        let width = area.width.min(76);
        let height = area
            .height
            .min((items.len().max(1) + 4).min(u16::MAX as usize) as u16);
        let dialog = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, dialog);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(truncate_with_ellipsis(&title, width.saturating_sub(2)));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);
        let areas = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);
        if self.loading {
            frame.render_widget(Paragraph::new("Loading models..."), areas[0]);
        } else if let Some(error) = &self.error {
            frame.render_widget(
                Paragraph::new(error.as_str()).style(Style::default().fg(Color::Red)),
                areas[0],
            );
        } else {
            let list = List::new(items).highlight_symbol("› ").highlight_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
            frame.render_stateful_widget(
                list,
                areas[0],
                &mut ListState::default().with_selected(Some(selected)),
            );
        }
        let help = if self.error.is_some() {
            "r Retry · Esc Cancel"
        } else {
            "↑/↓ Select · Enter Confirm · Esc Back"
        };
        frame.render_widget(
            Paragraph::new(help).style(Style::default().fg(Color::DarkGray)),
            areas[2],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Screen, Tui,
        test_support::{dispatch, key, mouse_scroll},
    };
    use crossterm::event::{KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_harness::{Harness, test_support::TestHarness};

    async fn ui_with_models(harness: &TestHarness) -> Tui {
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        let mut catalog = harness.list_models(ui.app.working_dir()).await.unwrap();
        catalog.models.push(HarnessModel {
            id: "other-model".to_owned(),
            display_name: "Other model".to_owned(),
            reasoning_efforts: ["medium", "high"]
                .into_iter()
                .map(|effort| ReasoningEffort {
                    effort: effort.to_owned(),
                    description: format!("{effort} reasoning"),
                })
                .collect(),
            default_reasoning_effort: "medium".to_owned(),
        });
        ui.threads.models.apply_catalog(Ok(catalog), &mut ui.app);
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
    async fn model_and_effort_picker_updates_footer_and_creates_with_that_selection() {
        for redraw in [false, true] {
            let harness = TestHarness::default();
            let mut ui = ui_with_models(&harness).await;
            assert!(render(&ui, 100, 14).contains("Test Test model low [m]"));
            dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
            let text = render(&ui, 100, 14);
            assert!(text.contains("Choose a model"));
            assert!(text.contains("Test Test model"));
            assert!(text.contains("Test Other model"));
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
            dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            let text = render(&ui, 100, 14);
            assert!(text.contains("Test Other model · reasoning effort"));
            assert!(text.contains("› medium"));
            assert!(text.contains("high reasoning"));
            assert!(text.contains("Test Test model low [m]"));
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
            dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            assert!(!ui.threads.models.is_open());
            assert!(render(&ui, 100, 14).contains("Test Other model high [m]"));

            if redraw {
                let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
                ui.execute_thread_action(
                    super::super::ThreadAction::Create,
                    &harness,
                    &mut terminal,
                )
                .await
                .unwrap();
            } else {
                dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
            }
            assert_eq!(ui.screen, Screen::Conversation);
            assert!(ui.app.submit_prompt("hello".to_owned(), &harness).await);
            let expected = ModelSettings {
                model: Some("other-model".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            };
            assert_eq!(
                harness.created_settings.lock().unwrap().as_slice(),
                std::slice::from_ref(&expected)
            );
            assert_eq!(*harness.started_settings.lock().unwrap(), [expected]);
        }
    }

    #[tokio::test]
    async fn popup_captures_shortcuts_and_escape_keeps_the_previous_selection() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        let previous = ui.app.new_thread_settings().clone();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        for code in ['n', 'd', 'w', 'q'] {
            let event = key(KeyCode::Char(code));
            assert!(!ui.is_thread_action_event(&event));
            dispatch(&mut ui, event, &harness).await;
        }
        assert!(harness.created_settings.lock().unwrap().is_empty());
        assert!(ui.threads.pending_delete.is_none());
        dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
        assert_eq!(ui.threads.selected, 0);
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            dispatch(
                &mut ui,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                    kind,
                )),
                &harness,
            )
            .await;
        }
        assert!(ui.threads.models.is_open());
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(render(&ui, 100, 14).contains("Choose a model"));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(*ui.app.new_thread_settings(), previous);
    }

    #[tokio::test]
    async fn loading_and_failed_catalogs_can_be_cancelled_and_retried() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), "Test");
        ui.threads.models.request_refresh();
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        assert!(harness.created_settings.lock().unwrap().is_empty());
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        assert!(render(&ui, 100, 14).contains("Loading models..."));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        ui.threads
            .models
            .apply_catalog(Err(anyhow::anyhow!("catalog unavailable")), &mut ui.app);
        let text = render(&ui, 100, 14);
        assert!(text.contains("catalog unavailable"));
        assert!(text.contains("r Retry"));
        dispatch(&mut ui, key(KeyCode::Char('r')), &harness).await;
        assert!(ui.threads.models.loading);
        assert!(ui.threads.models.refresh_requested);
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.threads.models.is_open());
        ui.threads
            .models
            .apply_catalog(harness.list_models(ui.app.working_dir()).await, &mut ui.app);
        assert!(render(&ui, 100, 14).contains("Test Test model low [m]"));
    }

    #[tokio::test]
    async fn long_model_lists_scroll_and_small_terminals_render() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        for index in 0..100 {
            let mut model = ui.threads.models.models[0].clone();
            model.display_name = format!("Model {index:03}");
            ui.threads.models.models.push(model);
        }
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        dispatch(&mut ui, key(KeyCode::End), &harness).await;
        assert!(render(&ui, 100, 12).contains("› Test Model 099"));
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&ui, size.0, size.1);
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&ui, size.0, size.1);
        }
    }
}
