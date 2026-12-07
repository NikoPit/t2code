use std::cell::Cell;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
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

#[derive(Clone, Copy, Default)]
pub(crate) enum ModelPickerTarget {
    #[default]
    NewThread,
    CurrentThread,
}

#[derive(Default)]
struct Search {
    query: String,
    active: bool,
}

#[derive(Default)]
pub(crate) struct ModelPickerView {
    models: Vec<HarnessModel>,
    harness_name: String,
    stage: Option<Stage>,
    model_search: Search,
    effort_search: Search,
    visible_rows: Cell<usize>,
    pub(crate) loading: bool,
    error: Option<String>,
    pub(crate) refresh_requested: bool,
    target: ModelPickerTarget,
}

impl ModelPickerView {
    pub(crate) fn display_name(&self, id: &str) -> Option<&str> {
        self.models
            .iter()
            .find(|model| model.id == id)
            .map(|model| model.display_name.as_str())
    }

    pub(crate) fn is_open(&self) -> bool {
        self.stage.is_some()
    }

    pub(crate) fn request_refresh(&mut self) {
        self.loading = true;
        self.error = None;
        self.refresh_requested = true;
    }

    pub(crate) fn open(
        &mut self,
        settings: &ModelSettings,
        harness_name: &str,
        target: ModelPickerTarget,
    ) {
        harness_name.clone_into(&mut self.harness_name);
        self.target = target;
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
                if matches!(self.target, ModelPickerTarget::NewThread)
                    && app.new_thread_settings().model.is_none()
                {
                    app.set_new_thread_settings(catalog.default_settings);
                }
                if self.is_open() {
                    let settings = match self.target {
                        ModelPickerTarget::NewThread => app.new_thread_settings(),
                        ModelPickerTarget::CurrentThread => app.focused_model_settings(),
                    };
                    self.stage = Some(Stage::Models {
                        selected: self.model_index(settings),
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
        let query = self.search().query.to_lowercase();
        match self.stage {
            Some(Stage::Models { .. }) => self
                .models
                .iter()
                .enumerate()
                .filter_map(|(index, model)| {
                    (format!("{} {}", self.harness_name, model.display_name)
                        .to_lowercase()
                        .contains(&query)
                        || format!("{} {}", self.harness_name, model.id)
                            .to_lowercase()
                            .contains(&query))
                    .then_some(index)
                })
                .collect(),
            Some(Stage::Efforts { model, .. }) => self
                .efforts(model)
                .iter()
                .enumerate()
                .filter_map(|(index, option)| {
                    option
                        .effort
                        .to_lowercase()
                        .contains(&query)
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

    fn navigation_key(key: KeyEvent, searching: bool) -> Option<KeyCode> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('p' | 'k'), KeyModifiers::CONTROL) => Some(KeyCode::Up),
            (KeyCode::Char('n' | 'j'), KeyModifiers::CONTROL) => Some(KeyCode::Down),
            (KeyCode::Char('b'), KeyModifiers::CONTROL) => Some(KeyCode::PageUp),
            (KeyCode::Char('f'), KeyModifiers::CONTROL) => Some(KeyCode::PageDown),
            (KeyCode::Char('k'), KeyModifiers::NONE) if !searching => Some(KeyCode::Up),
            (KeyCode::Char('j'), KeyModifiers::NONE) if !searching => Some(KeyCode::Down),
            (
                code @ (KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End),
                KeyModifiers::NONE,
            ) => Some(code),
            _ => None,
        }
    }

    pub(crate) fn accepts_repeat(&self, key: KeyEvent) -> bool {
        self.is_open()
            && (Self::navigation_key(key, self.search().active).is_some()
                || self.search().active
                    && matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace)
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty())
    }

    fn cancel(&mut self) {
        if self.search().active {
            *self.search_mut() = Search::default();
            self.reconcile_selection();
        } else {
            self.go_back();
        }
    }

    fn go_back(&mut self) {
        self.stage = match self.stage {
            Some(Stage::Efforts { model, .. }) => Some(Stage::Models { selected: model }),
            _ => None,
        };
        self.reconcile_selection();
    }

    pub(crate) fn handle_event(&mut self, event: Event, app: &mut App) {
        let searching = self.search().active;
        let code = match event {
            Event::Paste(text) if searching => {
                self.search_mut()
                    .query
                    .extend(text.chars().filter(|ch| !ch.is_control()));
                self.reconcile_selection();
                return;
            }
            Event::Key(key) => {
                if key.code == KeyCode::Esc && key.modifiers.is_empty()
                    || key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL
                {
                    self.cancel();
                    return;
                }
                if let Some(code) = Self::navigation_key(key, searching) {
                    code
                } else if searching && (key.modifiers - KeyModifiers::SHIFT).is_empty() {
                    match key.code {
                        KeyCode::Backspace => {
                            self.search_mut().query.pop();
                        }
                        KeyCode::Char(ch) if !ch.is_control() => self.search_mut().query.push(ch),
                        KeyCode::Enter => {
                            self.accept(app);
                            return;
                        }
                        _ => return,
                    }
                    self.reconcile_selection();
                    return;
                } else if key.modifiers.is_empty()
                    || key.code == KeyCode::Char('/') && key.modifiers == KeyModifiers::SHIFT
                {
                    key.code
                } else {
                    return;
                }
            }
            Event::Mouse(mouse) if mouse.modifiers.is_empty() => match mouse.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => return,
            },
            _ => return,
        };
        if matches!(code, KeyCode::Left | KeyCode::Char('h')) {
            if matches!(self.stage, Some(Stage::Efforts { .. })) {
                self.go_back();
            }
            return;
        }
        if code == KeyCode::Char('/') {
            self.search_mut().active = true;
            return;
        }
        if self.error.is_some() && code == KeyCode::Char('r') {
            self.request_refresh();
            return;
        }
        if self.loading || self.models.is_empty() {
            return;
        }
        if code == KeyCode::Enter {
            self.accept(app);
            return;
        }
        if let KeyCode::Char(ch @ '1'..='9') = code {
            let index = ch as usize - '1' as usize;
            let count = match self.stage {
                Some(Stage::Models { .. }) => self.models.len(),
                Some(Stage::Efforts { model, .. }) => self.efforts(model).len(),
                None => return,
            };
            if index < count {
                *self.selected_mut().unwrap() = index;
                self.accept(app);
            }
            return;
        }
        let visible = self.visible_indices();
        if visible.is_empty() {
            return;
        }
        let page_size = self.visible_rows.get().max(1);
        let Some(selected) = self.selected_mut() else {
            return;
        };
        let position = visible
            .iter()
            .position(|index| index == selected)
            .unwrap_or(0);
        match code {
            KeyCode::Up => *selected = visible[(position + visible.len() - 1) % visible.len()],
            KeyCode::Down => *selected = visible[(position + 1) % visible.len()],
            KeyCode::PageUp => *selected = visible[position.saturating_sub(page_size)],
            KeyCode::PageDown => {
                *selected = visible[position.saturating_add(page_size).min(visible.len() - 1)]
            }
            KeyCode::Home => *selected = visible[0],
            KeyCode::End => *selected = *visible.last().unwrap(),
            _ => {}
        }
    }

    fn accept(&mut self, app: &mut App) {
        if self.loading || self.error.is_some() {
            return;
        }
        if self.visible_indices().is_empty() {
            self.go_back();
            return;
        }
        match self.stage {
            Some(Stage::Models { selected: model }) => {
                let efforts = self.efforts(model);
                if efforts.len() == 1 && !matches!(efforts[0].effort.as_str(), "max" | "ultra") {
                    self.apply_selection(model, &efforts[0].effort, app);
                    return;
                }
                let current = match self.target {
                    ModelPickerTarget::NewThread => app.new_thread_settings(),
                    ModelPickerTarget::CurrentThread => app.focused_model_settings(),
                };
                let effort = if Some(&self.models[model].id) == current.model.as_ref() {
                    current
                        .reasoning_effort
                        .as_deref()
                        .unwrap_or(&self.models[model].default_reasoning_effort)
                } else {
                    &self.models[model].default_reasoning_effort
                };
                let selected = efforts
                    .iter()
                    .position(|option| option.effort == effort)
                    .or_else(|| {
                        efforts.iter().position(|option| {
                            option.effort == self.models[model].default_reasoning_effort
                        })
                    })
                    .unwrap_or(0);
                self.stage = Some(Stage::Efforts { model, selected });
                self.effort_search = Search::default();
            }
            Some(Stage::Efforts { model, selected }) => {
                self.apply_selection(model, &self.efforts(model)[selected].effort, app);
            }
            None => {}
        }
    }

    fn apply_selection(&mut self, model: usize, effort: &str, app: &mut App) {
        let settings = ModelSettings {
            model: Some(self.models[model].id.clone()),
            reasoning_effort: (effort != "default").then(|| effort.to_owned()),
        };
        match self.target {
            ModelPickerTarget::NewThread => app.set_new_thread_settings(settings),
            ModelPickerTarget::CurrentThread => app.set_focused_model_settings(settings),
        }
        self.stage = None;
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

    pub(crate) fn draw(&self, frame: &mut ratatui::Frame<'_>, harness_name: &str) {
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
        let show_search = search.active;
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
        self.visible_rows.set(areas[0].height as usize);
        if show_search {
            let query = format!("/{}", search.query);
            let offset = query
                .width()
                .saturating_sub(areas[1].width.saturating_sub(1) as usize)
                .min(u16::MAX as usize) as u16;
            frame.render_widget(Paragraph::new(query.as_str()).scroll((0, offset)), areas[1]);
            if search.active && areas[1].width > 0 && areas[1].height > 0 {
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
    use std::collections::VecDeque;

    use crossterm::event::{KeyEvent, KeyEventKind, KeyModifiers};
    use futures_util::stream;
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_harness::{Harness, test_support::TestHarness};

    async fn ui_with_models(harness: &TestHarness) -> Tui {
        let mut ui = Tui::with_config(std::env::temp_dir(), "Test", t2code_app::Config::default());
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

    #[tokio::test]
    async fn model_command_opens_picker_for_the_current_conversation() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        ui.app
            .apply_thread_refresh_result(Ok(vec![t2code_harness::test_support::test_thread()]));
        ui.app
            .open_loaded_thread(t2code_harness::test_support::test_thread(), Vec::new());
        ui.screen = Screen::Conversation;

        for character in "/model".chars() {
            dispatch(&mut ui, key(KeyCode::Char(character)), &harness).await;
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        assert!(ui.threads.models.is_open());
        assert!(render(&ui, 100, 14).contains("Test Test model"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            ui.app.focused_model_settings().model.as_deref(),
            Some("test-model")
        );
        assert!(render(&ui, 100, 14).contains("Test Test model low"));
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
                    &mut stream::pending(),
                    &mut VecDeque::new(),
                )
                .await
                .unwrap();
            } else {
                dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
            }
            assert_eq!(ui.screen, Screen::Conversation);
            assert!(
                ui.app
                    .submit_prompt("hello".to_owned(), Vec::new(), &harness)
                    .await
            );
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
        let mut ui = Tui::with_config(std::env::temp_dir(), "Test", t2code_app::Config::default());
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
    async fn picker_back_keys_return_to_models_and_cancel_keys_close_the_current_page() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        let previous = ui.app.new_thread_settings().clone();
        for cancel in [key(KeyCode::Esc), control_key('c')] {
            dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
            for effort_page in [false, true] {
                if effort_page {
                    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
                }
                for back in [KeyCode::Left, KeyCode::Char('h')] {
                    dispatch(&mut ui, key(back), &harness).await;
                    assert!(matches!(
                        ui.threads.models.stage,
                        Some(Stage::Models { .. })
                    ));
                    assert_eq!(*ui.app.new_thread_settings(), previous);
                    if effort_page {
                        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
                    }
                }
                for code in [KeyCode::Right, KeyCode::Char('l'), KeyCode::Char('q')] {
                    dispatch(&mut ui, key(code), &harness).await;
                    assert!(ui.threads.models.is_open());
                    assert_eq!(
                        matches!(ui.threads.models.stage, Some(Stage::Efforts { .. })),
                        effort_page
                    );
                }
            }
            dispatch(&mut ui, cancel.clone(), &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { .. })
            ));
            dispatch(&mut ui, cancel, &harness).await;
            assert!(!ui.threads.models.is_open());
            assert_eq!(ui.screen, Screen::Threads);
            assert_eq!(*ui.app.new_thread_settings(), previous);
            assert!(ui.quit_deadline.is_none());
        }
    }

    fn control_key(ch: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
    }

    #[tokio::test]
    async fn codex_navigation_wraps_supports_control_keys_and_number_selection() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        for up in [
            key(KeyCode::Up),
            key(KeyCode::Char('k')),
            control_key('p'),
            control_key('k'),
        ] {
            dispatch(&mut ui, up, &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: 1 })
            ));
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: 0 })
            ));
        }
        for down in [
            key(KeyCode::Down),
            key(KeyCode::Char('j')),
            control_key('n'),
            control_key('j'),
        ] {
            dispatch(&mut ui, key(KeyCode::End), &harness).await;
            dispatch(&mut ui, down, &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: 0 })
            ));
        }
        dispatch(&mut ui, key(KeyCode::Char('9')), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: 0 })
        ));
        dispatch(&mut ui, key(KeyCode::Char('2')), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Efforts {
                model: 1,
                selected: 0
            })
        ));
        dispatch(&mut ui, key(KeyCode::Char('2')), &harness).await;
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
    async fn a_model_with_one_supported_effort_is_selected_without_an_effort_page() {
        for custom in [false, true] {
            let harness = TestHarness::default();
            let mut ui = ui_with_models(&harness).await;
            let model = &mut ui.threads.models.models[1];
            model.reasoning_efforts = if custom {
                Vec::new()
            } else {
                vec![ReasoningEffort {
                    effort: "high".to_owned(),
                    description: "More reasoning".to_owned(),
                }]
            };
            dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
            dispatch(&mut ui, key(KeyCode::Char('2')), &harness).await;
            assert!(!ui.threads.models.is_open());
            assert_eq!(
                ui.app.new_thread_settings().model.as_deref(),
                Some("other-model")
            );
            assert_eq!(
                ui.app.new_thread_settings().reasoning_effort.as_deref(),
                Some(if custom { "medium" } else { "high" })
            );
        }
    }

    #[tokio::test]
    async fn page_navigation_moves_by_visible_rows_and_clamps_at_each_end() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        for index in 0..20 {
            let mut model = ui.threads.models.models[0].clone();
            model.id = format!("model-{index}");
            ui.threads.models.models.push(model);
        }
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        render(&ui, 100, 8);
        for down in [key(KeyCode::PageDown), control_key('f')] {
            dispatch(&mut ui, key(KeyCode::Home), &harness).await;
            dispatch(&mut ui, down, &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: 6 })
            ));
        }
        dispatch(&mut ui, key(KeyCode::End), &harness).await;
        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: 21 })
        ));
        dispatch(&mut ui, control_key('b'), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: 15 })
        ));
        dispatch(&mut ui, key(KeyCode::Home), &harness).await;
        dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: 0 })
        ));
    }

    async fn type_query(ui: &mut Tui, text: &str, harness: &TestHarness) {
        dispatch(ui, key(KeyCode::Char('/')), harness).await;
        for ch in text.chars() {
            dispatch(ui, key(KeyCode::Char(ch)), harness).await;
        }
    }

    #[tokio::test]
    async fn model_search_matches_harness_name_and_model_labels_or_ids() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        ui.harness_name = "Codex";
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        for (query, expected) in [
            ("CODEX", vec![0, 1]),
            ("codex other model", vec![1]),
            ("codex other-model", vec![1]),
            ("Other model", vec![1]),
            ("other-model", vec![1]),
            ("unknown-harness", vec![]),
        ] {
            type_query(&mut ui, query, &harness).await;
            assert_eq!(
                ui.threads.models.visible_indices(),
                expected,
                "query: {query}"
            );
            if expected == [1] {
                assert!(render(&ui, 100, 14).contains("› Codex Other model"));
            }
            dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        }
        type_query(&mut ui, "codex other", &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Efforts { model: 1, .. })
        ));
        dispatch(&mut ui, key(KeyCode::Left), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&ui, 100, 14).contains("/codex other"));
    }

    #[tokio::test]
    async fn effort_search_matches_names_and_ignores_descriptions_and_harness() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        ui.threads.models.models[1].reasoning_efforts[0].description =
            "High quality reasoning".to_owned();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('2')), &harness).await;
        for (query, expected) in [
            ("HIGH", vec![1]),
            ("med", vec![0]),
            ("reasoning", vec![]),
            ("quality", vec![]),
            ("Test", vec![]),
        ] {
            type_query(&mut ui, query, &harness).await;
            assert_eq!(
                ui.threads.models.visible_indices(),
                expected,
                "query: {query}"
            );
            dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        }
        assert!(render(&ui, 100, 14).contains("High quality reasoning"));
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
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Efforts { model: 1, .. })
        ));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&ui, 100, 14).contains("/OTHER"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        type_query(&mut ui, "HIGH", &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&ui, 100, 14).contains("› high    high reasoning"));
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
    async fn escape_clears_search_and_enter_with_no_matches_cancels_the_page() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        let previous = ui.app.new_thread_settings().clone();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        type_query(&mut ui, "q", &harness).await;
        assert!(render(&ui, 100, 14).contains("No matches"));
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&ui, size.0, size.1);
        }
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(ui.threads.models.is_open());
        assert!(!ui.threads.models.search().active);
        assert_eq!(ui.threads.models.visible_indices(), [0, 1]);

        type_query(&mut ui, "1", &harness).await;
        assert!(ui.threads.models.visible_indices().is_empty());
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { .. })
        ));
        dispatch(&mut ui, key(KeyCode::Backspace), &harness).await;
        dispatch(&mut ui, Event::Paste("other-model".to_owned()), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        dispatch(&mut ui, control_key('c'), &harness).await;
        assert!(ui.threads.models.is_open());
        assert!(!ui.threads.models.search().active);
        assert_eq!(ui.threads.models.visible_indices(), [0, 1]);
        type_query(&mut ui, "no-match", &harness).await;
        for code in [KeyCode::Down, KeyCode::Up, KeyCode::End] {
            dispatch(&mut ui, key(code), &harness).await;
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(*ui.app.new_thread_settings(), previous);
    }

    #[tokio::test]
    async fn arrows_and_control_navigation_work_while_searching() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        type_query(&mut ui, "model", &harness).await;
        for navigate in [key(KeyCode::Down), control_key('n')] {
            dispatch(&mut ui, key(KeyCode::Home), &harness).await;
            dispatch(&mut ui, navigate, &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: 1 })
            ));
        }
        dispatch(&mut ui, key(KeyCode::Char('h')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('q')), &harness).await;
        assert_eq!(ui.threads.models.search().query, "modelhq");
        assert!(ui.threads.models.is_open());
    }
}
