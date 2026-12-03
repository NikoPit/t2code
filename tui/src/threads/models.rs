use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
};
use t2code_app::App;
use t2code_harness::{HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort};
use unicode_width::UnicodeWidthStr;

enum Stage {
    Models { selected: usize },
    Efforts { model: usize, selected: usize },
}

#[derive(Default)]
struct Search {
    query: String,
    draft: Option<String>,
}

impl Search {
    fn text(&self) -> &str {
        self.draft.as_deref().unwrap_or(&self.query)
    }
}

#[derive(Default)]
pub(crate) struct ModelPickerView {
    models: Vec<HarnessModel>,
    stage: Option<Stage>,
    model_search: Search,
    effort_search: Search,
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
        self.model_search = Search::default();
        self.effort_search = Search::default();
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
                    self.reconcile_selection();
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

    fn search(&self) -> &Search {
        match self.stage {
            Some(Stage::Efforts { .. }) => &self.effort_search,
            _ => &self.model_search,
        }
    }

    fn search_mut(&mut self) -> &mut Search {
        match self.stage {
            Some(Stage::Efforts { .. }) => &mut self.effort_search,
            _ => &mut self.model_search,
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        let query = self.search().text().to_lowercase();
        match self.stage {
            Some(Stage::Models { .. }) => self
                .models
                .iter()
                .enumerate()
                .filter_map(|(index, model)| {
                    (model.display_name.to_lowercase().contains(&query)
                        || model.id.to_lowercase().contains(&query))
                    .then_some(index)
                })
                .collect(),
            Some(Stage::Efforts { model, .. }) => self
                .efforts(model)
                .iter()
                .enumerate()
                .filter_map(|(index, option)| {
                    (option.effort.to_lowercase().contains(&query)
                        || option.description.to_lowercase().contains(&query))
                    .then_some(index)
                })
                .collect(),
            None => Vec::new(),
        }
    }

    fn selected_mut(&mut self) -> Option<&mut usize> {
        match self.stage.as_mut()? {
            Stage::Models { selected } | Stage::Efforts { selected, .. } => Some(selected),
        }
    }

    fn reconcile_selection(&mut self) {
        let visible = self.visible_indices();
        if let Some(selected) = self.selected_mut()
            && !visible.contains(selected)
        {
            *selected = visible.first().copied().unwrap_or(0);
        }
    }

    pub(crate) fn accepts_repeat(&self, code: KeyCode) -> bool {
        self.is_open()
            && (matches!(code, KeyCode::Up | KeyCode::Down)
                || if self.search().draft.is_some() {
                    matches!(code, KeyCode::Char(_) | KeyCode::Backspace)
                } else {
                    matches!(code, KeyCode::Char('j' | 'k'))
                })
    }

    fn go_back(&mut self) {
        self.stage = match self.stage {
            Some(Stage::Efforts { model, .. }) => Some(Stage::Models { selected: model }),
            _ => None,
        };
        self.reconcile_selection();
    }

    pub(super) fn handle_event(&mut self, event: Event, app: &mut App) {
        if self.search().draft.is_some() {
            if let Event::Paste(text) = &event {
                self.search_mut()
                    .draft
                    .as_mut()
                    .unwrap()
                    .extend(text.chars().filter(|ch| !ch.is_control()));
                self.reconcile_selection();
                return;
            }
            if let Event::Key(key) = &event {
                if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
                    return;
                }
                let search = self.search_mut();
                match key.code {
                    KeyCode::Esc => search.draft = None,
                    KeyCode::Enter => search.query = search.draft.take().unwrap(),
                    KeyCode::Backspace => {
                        search.draft.as_mut().unwrap().pop();
                    }
                    KeyCode::Char(ch) => search.draft.as_mut().unwrap().push(ch),
                    _ => return,
                }
                self.reconcile_selection();
                return;
            }
        }
        let code = match event {
            Event::Key(key)
                if key.modifiers.is_empty()
                    || key.code == KeyCode::Char('/') && key.modifiers == KeyModifiers::SHIFT =>
            {
                key.code
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => return,
            },
            _ => return,
        };
        if code == KeyCode::Char('q') {
            self.stage = None;
            return;
        }
        if code == KeyCode::Left {
            if matches!(self.stage, Some(Stage::Efforts { .. })) {
                self.go_back();
            }
            return;
        }
        if matches!(code, KeyCode::Esc | KeyCode::Char('h')) {
            self.go_back();
            return;
        }
        if code == KeyCode::Char('/') {
            let search = self.search_mut();
            search.draft = Some(search.query.clone());
            return;
        }
        if self.error.is_some() && code == KeyCode::Char('r') {
            self.request_refresh();
            return;
        }
        if self.loading || self.models.is_empty() {
            return;
        }
        let visible = self.visible_indices();
        if visible.is_empty() {
            return;
        }
        let Some(selected) = self.selected_mut() else {
            return;
        };
        let position = visible
            .iter()
            .position(|index| index == selected)
            .unwrap_or(0);
        match code {
            KeyCode::Up | KeyCode::Char('k') => *selected = visible[position.saturating_sub(1)],
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = visible[(position + 1).min(visible.len() - 1)]
            }
            KeyCode::Home => *selected = visible[0],
            KeyCode::End => *selected = *visible.last().unwrap(),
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
                    self.effort_search = Search::default();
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
            Span::styled(label, Style::default().fg(Color::White)),
            Span::styled(" [", muted),
            Span::styled("m", muted.add_modifier(Modifier::BOLD)),
            Span::styled("]", muted),
        ])
    }

    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, harness_name: &str) {
        let Some(stage) = &self.stage else { return };
        let visible = self.visible_indices();
        let (items, selected) = match *stage {
            Stage::Models { selected } => (
                visible
                    .iter()
                    .map(|&index| {
                        ListItem::new(format!(
                            "{harness_name} {}",
                            self.models[index].display_name
                        ))
                    })
                    .collect::<Vec<_>>(),
                visible.iter().position(|&index| index == selected),
            ),
            Stage::Efforts { model, selected } => {
                let efforts = self.efforts(model);
                let effort_width = efforts
                    .iter()
                    .map(|option| option.effort.width())
                    .max()
                    .unwrap_or(0);
                let items = visible
                    .iter()
                    .map(|&index| {
                        let option = &efforts[index];
                        let label = if option.description.is_empty() {
                            option.effort.clone()
                        } else {
                            let padding = " ".repeat(effort_width - option.effort.width() + 2);
                            format!("{}{padding}{}", option.effort, option.description)
                        };
                        ListItem::new(label)
                    })
                    .collect();
                (items, visible.iter().position(|&index| index == selected))
            }
        };
        let area = frame.area();
        let width = area.width.min(76);
        let search = self.search();
        let show_search = search.draft.is_some() || !search.query.is_empty();
        let height = area
            .height
            .min((items.len().max(1) + 2 + usize::from(show_search)).min(u16::MAX as usize) as u16);
        let dialog = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, dialog);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);
        let areas = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(u16::from(show_search)),
        ])
        .split(inner);
        if show_search {
            let query = format!("/{}", search.text());
            let offset = query
                .width()
                .saturating_sub(areas[1].width.saturating_sub(1) as usize)
                .min(u16::MAX as usize) as u16;
            frame.render_widget(Paragraph::new(query.as_str()).scroll((0, offset)), areas[1]);
            if search.draft.is_some() && areas[1].width > 0 && areas[1].height > 0 {
                let cursor = query
                    .width()
                    .saturating_sub(offset as usize)
                    .min(areas[1].width.saturating_sub(1) as usize)
                    as u16;
                frame.set_cursor_position((areas[1].x + cursor, areas[1].y));
            }
        }
        if self.loading {
            frame.render_widget(Paragraph::new("Loading models..."), areas[0]);
        } else if let Some(error) = &self.error {
            frame.render_widget(
                Paragraph::new(error.as_str()).style(Style::default().fg(Color::Red)),
                areas[0],
            );
        } else if items.is_empty() {
            frame.render_widget(
                Paragraph::new("No matches").style(Style::default().fg(Color::DarkGray)),
                areas[0],
            );
        } else {
            let list = List::new(items)
                .highlight_symbol(Line::from(Span::styled(
                    "› ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )))
                .highlight_style(
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                );
            frame.render_stateful_widget(
                list,
                areas[0],
                &mut ListState::default().with_selected(selected),
            );
        }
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

    fn assert_selection_style(ui: &Tui) {
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        terminal.draw(|frame| crate::draw(frame, ui)).unwrap();
        let cells = &terminal.backend().buffer().content;
        let marker = cells.iter().position(|cell| cell.symbol() == "›").unwrap();
        for (index, color) in [(marker, Color::Cyan), (marker + 2, Color::White)] {
            assert_eq!(cells[index].fg, color);
            assert!(cells[index].modifier.contains(Modifier::BOLD));
        }
    }

    #[tokio::test]
    async fn model_and_effort_picker_updates_footer_and_creates_with_that_selection() {
        for redraw in [false, true] {
            let harness = TestHarness::default();
            let mut ui = ui_with_models(&harness).await;
            assert!(render(&ui, 100, 14).contains("Test Test model low [m]"));
            dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
            let text = render(&ui, 100, 14);
            assert!(!text.contains("Choose a model"));
            assert!(!text.contains("Enter Confirm"));
            assert!(text.contains("[m]"));
            assert!(text.contains("Test Test model"));
            assert!(text.contains("Test Other model"));
            assert_selection_style(&ui);
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
            dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            let text = render(&ui, 100, 14);
            assert!(!text.contains("reasoning effort"));
            assert!(!text.contains("Enter Confirm"));
            assert!(text.contains("› medium"));
            assert!(text.contains("medium  medium reasoning"));
            assert!(text.contains("high    high reasoning"));
            assert!(text.contains("Test Test model low [m]"));
            assert_selection_style(&ui);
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
        for code in ['n', 'd', 'w'] {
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
        assert!(render(&ui, 100, 14).contains("Test Other model"));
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
        assert!(!text.contains("r Retry"));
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

    #[tokio::test]
    async fn back_keys_return_to_models_and_q_closes_either_page() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        let previous = ui.app.new_thread_settings().clone();
        for back in [KeyCode::Left, KeyCode::Char('h'), KeyCode::Esc] {
            dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
            dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            dispatch(&mut ui, key(back), &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: 1 })
            ));
            dispatch(&mut ui, key(back), &harness).await;
            if back == KeyCode::Left {
                assert!(matches!(
                    ui.threads.models.stage,
                    Some(Stage::Models { selected: 1 })
                ));
                assert_eq!(*ui.app.new_thread_settings(), previous);
                dispatch(&mut ui, key(KeyCode::Char('q')), &harness).await;
            } else {
                assert!(!ui.threads.models.is_open());
            }
        }
        for efforts in [false, true] {
            dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
            if efforts {
                dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            }
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                dispatch(
                    &mut ui,
                    Event::Key(KeyEvent::new_with_kind(
                        KeyCode::Char('q'),
                        KeyModifiers::NONE,
                        kind,
                    )),
                    &harness,
                )
                .await;
                assert!(ui.threads.models.is_open());
            }
            dispatch(&mut ui, key(KeyCode::Char('q')), &harness).await;
            assert!(!ui.threads.models.is_open());
            assert_eq!(ui.screen, Screen::Threads);
            assert_eq!(*ui.app.new_thread_settings(), previous);
        }
    }

    async fn type_query(ui: &mut Tui, text: &str, harness: &TestHarness) {
        dispatch(ui, key(KeyCode::Char('/')), harness).await;
        for ch in text.chars() {
            dispatch(ui, key(KeyCode::Char(ch)), harness).await;
        }
    }

    #[tokio::test]
    async fn search_selects_the_matching_model_and_effort_and_keeps_model_filter_when_going_back() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        type_query(&mut ui, "OTHER", &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        let text = render(&ui, 100, 14);
        assert!(text.contains("› Test Other model"));
        assert!(text.contains("/OTHER"));
        assert!(ui.threads.models.is_open());
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: 1 })
        ));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Efforts { model: 1, .. })
        ));
        dispatch(&mut ui, key(KeyCode::Left), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&ui, 100, 14).contains("/OTHER"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        type_query(&mut ui, "high reasoning", &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&ui, 100, 14).contains("› high    high reasoning"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            *ui.app.new_thread_settings(),
            ModelSettings {
                model: Some("other-model".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );
    }

    #[tokio::test]
    async fn search_cancellation_empty_results_and_editing_do_not_activate_entries() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        let previous = ui.app.new_thread_settings().clone();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        type_query(&mut ui, "q", &harness).await;
        assert!(render(&ui, 100, 14).contains("No matches"));
        assert!(ui.threads.models.is_open());
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&ui, size.0, size.1);
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        for code in [KeyCode::Down, KeyCode::Up, KeyCode::End, KeyCode::Enter] {
            dispatch(&mut ui, key(code), &harness).await;
        }
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { .. })
        ));
        assert_eq!(*ui.app.new_thread_settings(), previous);

        dispatch(&mut ui, key(KeyCode::Char('/')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Backspace), &harness).await;
        dispatch(&mut ui, Event::Paste("other-model".to_owned()), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.threads.models.search().text(), "q");
        assert!(ui.threads.models.visible_indices().is_empty());

        dispatch(&mut ui, key(KeyCode::Char('/')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Backspace), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [0, 1]);
        assert!(!render(&ui, 100, 14).contains("No matches"));
        dispatch(&mut ui, key(KeyCode::Char('q')), &harness).await;
        assert!(!ui.threads.models.is_open());
    }
}
