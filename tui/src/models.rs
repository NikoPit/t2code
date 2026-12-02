use std::{collections::HashMap, path::PathBuf};

use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use t2code_app::conversation::SessionId;
use t2code_harness::{Harness, HarnessModel, ModelCatalog, ModelSettings};

use crate::Tui;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(super) enum PickerTarget {
    NewThreads,
    Thread(SessionId),
}

pub(super) struct ModelPicker {
    target: PickerTarget,
    working_dir: PathBuf,
    harness_name: &'static str,
    current: ModelSettings,
    query: String,
    selected: usize,
    reasoning: Option<HarnessModel>,
    selected_level: usize,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct ModelsView {
    catalogs: HashMap<PathBuf, ModelCatalog>,
    errors: HashMap<PathBuf, String>,
    pub(super) request: Option<PathBuf>,
    pub(super) picker: Option<ModelPicker>,
    defaults_initialized: bool,
}

impl ModelsView {
    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, quit_pending: bool) {
        let Some(picker) = &self.picker else {
            return;
        };
        let area = frame.area();
        let width = area.width.min(84);
        let height = area.height.min(18);
        let dialog = Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, dialog);
        let title = if picker.reasoning.is_some() {
            " Reasoning level "
        } else {
            match picker.target {
                PickerTarget::NewThreads => " Model for new threads ",
                PickerTarget::Thread(_) => " Model for the next turn ",
            }
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);
        let areas = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .split(inner);
        let error = picker
            .error
            .as_ref()
            .or_else(|| self.errors.get(&picker.working_dir));
        if let Some(error) = error {
            frame.render_widget(
                Paragraph::new(error.as_str())
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(Color::Red)),
                areas[1],
            );
        }

        let (items, selected, description, hint) = if let Some(model) = &picker.reasoning {
            frame.render_widget(
                Paragraph::new(format!("{} · {}", picker.harness_name, model.name)),
                areas[0],
            );
            let items = model
                .reasoning_levels
                .iter()
                .map(|level| {
                    let default = if model.default_reasoning_level.as_ref() == Some(&level.id) {
                        " (default)"
                    } else {
                        ""
                    };
                    let current = if picker
                        .current
                        .model
                        .as_ref()
                        .is_some_and(|id| id == &model.id || id == &model.name)
                        && picker.current.reasoning_effort.as_ref() == Some(&level.id)
                    {
                        " [current]"
                    } else {
                        ""
                    };
                    ListItem::new(format!("{}{}{}", level.id, default, current))
                })
                .collect::<Vec<_>>();
            let description = model
                .reasoning_levels
                .get(picker.selected_level)
                .map(|level| level.description.as_str())
                .unwrap_or_default();
            (
                items,
                picker.selected_level,
                description,
                "Enter apply · Esc back",
            )
        } else {
            frame.render_widget(
                Paragraph::new(format!("Search: {}", picker.query)),
                areas[0],
            );
            if let Some(catalog) = self.catalogs.get(&picker.working_dir) {
                let matches = picker.matches(catalog);
                let items = matches
                    .iter()
                    .map(|model| {
                        let current = if picker.is_current(model, catalog) {
                            " [current]"
                        } else {
                            ""
                        };
                        ListItem::new(format!(
                            "{} · {}{}",
                            picker.harness_name, model.name, current
                        ))
                    })
                    .collect::<Vec<_>>();
                let description = matches
                    .get(picker.selected)
                    .map(|model| model.description.as_str())
                    .unwrap_or_default();
                if matches.is_empty() {
                    frame.render_widget(Paragraph::new("No matching models"), areas[1]);
                }
                (
                    items,
                    picker.selected,
                    description,
                    "Type to search · Enter select · Esc cancel",
                )
            } else {
                if error.is_none() {
                    frame.render_widget(Paragraph::new("Loading models..."), areas[1]);
                }
                (
                    Vec::new(),
                    0,
                    "",
                    if error.is_some() {
                        "Enter retry · Esc cancel"
                    } else {
                        "Esc cancel"
                    },
                )
            }
        };
        if !items.is_empty() && error.is_none() {
            let mut state = ListState::default().with_selected(Some(selected));
            frame.render_stateful_widget(
                List::new(items).highlight_symbol("› ").highlight_style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                areas[1],
                &mut state,
            );
        }
        frame.render_widget(
            Paragraph::new(description)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::DarkGray)),
            areas[2],
        );
        if quit_pending {
            crate::status::draw_quit_confirmation(frame, areas[3]);
        } else {
            frame.render_widget(
                Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
                areas[3],
            );
        }
    }
}

impl ModelPicker {
    fn matches<'a>(&self, catalog: &'a ModelCatalog) -> Vec<&'a HarnessModel> {
        let query = self.query.to_lowercase();
        catalog
            .models
            .iter()
            .filter(|model| {
                let text = format!(
                    "{} {} {} {}",
                    self.harness_name, model.name, model.id, model.description
                )
                .to_lowercase();
                query.split_whitespace().all(|word| text.contains(word))
            })
            .collect()
    }

    fn is_current(&self, model: &HarnessModel, catalog: &ModelCatalog) -> bool {
        let current = self
            .current
            .model
            .as_ref()
            .or(catalog.defaults.model.as_ref());
        current.is_some_and(|id| id == &model.id || id == &model.name)
    }

    fn select_current(&mut self, catalog: &ModelCatalog) {
        self.selected = self
            .matches(catalog)
            .iter()
            .position(|model| self.is_current(model, catalog))
            .unwrap_or(0);
    }
}

impl Tui {
    pub(super) fn open_model_picker(&mut self, target: PickerTarget, harness: &impl Harness) {
        let (working_dir, current) = match target {
            PickerTarget::NewThreads => (
                self.app.working_dir().to_path_buf(),
                self.app.new_thread_settings().clone(),
            ),
            PickerTarget::Thread(id) => {
                let Some(session) = self.app.conversation().session(id) else {
                    return;
                };
                let working_dir = session
                    .current_thread
                    .as_ref()
                    .and_then(|thread| thread.working_dir.clone())
                    .unwrap_or_else(|| self.app.working_dir().to_path_buf());
                let mut settings = session.settings.clone();
                if let Some(thread) = &session.current_thread {
                    settings.model = settings
                        .model
                        .or_else(|| (thread.model != "unknown").then(|| thread.model.clone()));
                    settings.reasoning_effort = settings.reasoning_effort.or_else(|| {
                        (thread.reasoning_effort != "default")
                            .then(|| thread.reasoning_effort.clone())
                    });
                }
                (working_dir, settings)
            }
        };
        let mut picker = ModelPicker {
            target,
            working_dir: working_dir.clone(),
            harness_name: harness.display_name(),
            current,
            query: String::new(),
            selected: 0,
            reasoning: None,
            selected_level: 0,
            error: None,
        };
        if let Some(catalog) = self.models.catalogs.get(&working_dir) {
            picker.select_current(catalog);
        } else {
            self.models.errors.remove(&working_dir);
            self.models.request = Some(working_dir);
        }
        self.models.picker = Some(picker);
    }

    pub(super) fn apply_model_catalog_result(
        &mut self,
        working_dir: PathBuf,
        result: anyhow::Result<ModelCatalog>,
    ) {
        if self.models.request.as_ref() == Some(&working_dir) {
            self.models.request = None;
        }
        match result {
            Ok(catalog) => {
                if working_dir == self.app.working_dir() && !self.models.defaults_initialized {
                    self.app.set_new_thread_settings(catalog.defaults.clone());
                    self.models.defaults_initialized = true;
                }
                if let Some(picker) = &mut self.models.picker
                    && picker.working_dir == working_dir
                    && picker.reasoning.is_none()
                {
                    if picker.current.model.is_none() {
                        picker.current = catalog.defaults.clone();
                    }
                    picker.select_current(&catalog);
                }
                self.models.errors.remove(&working_dir);
                self.models.catalogs.insert(working_dir, catalog);
            }
            Err(error) => {
                self.models
                    .errors
                    .insert(working_dir, format!("Could not load models: {error:#}"));
            }
        }
    }

    pub(super) fn new_thread_footer(&self, width: u16) -> Line<'static> {
        let settings = self.app.new_thread_settings();
        let model = settings.model.as_deref().unwrap_or("default");
        let name = self
            .models
            .catalogs
            .get(self.app.working_dir())
            .and_then(|catalog| catalog.models.iter().find(|entry| entry.id == model))
            .map_or(model, |entry| entry.name.as_str());
        let details = format!(
            "New threads: {} · {} · {}",
            self.harness_name,
            name,
            settings.reasoning_effort.as_deref().unwrap_or("default")
        );
        Line::from(vec![
            Span::styled(
                crate::wrapping::truncate_with_ellipsis(&details, width.saturating_sub(12)),
                Style::default().fg(Color::White),
            ),
            Span::styled("    m change", Style::default().fg(Color::DarkGray)),
        ])
    }

    pub(super) fn handle_model_picker_event(&mut self, event: Event) {
        let Some(mut picker) = self.models.picker.take() else {
            return;
        };
        let catalog = self.models.catalogs.get(&picker.working_dir);
        let count = picker
            .reasoning
            .as_ref()
            .map(|model| model.reasoning_levels.len())
            .unwrap_or_else(|| catalog.map_or(0, |catalog| picker.matches(catalog).len()));
        let selected = if picker.reasoning.is_some() {
            &mut picker.selected_level
        } else {
            &mut picker.selected
        };
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Esc => {
                    if picker.reasoning.take().is_none() {
                        return;
                    }
                    picker.error = None;
                }
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Down => *selected = (*selected + 1).min(count.saturating_sub(1)),
                KeyCode::PageUp => *selected = selected.saturating_sub(5),
                KeyCode::PageDown => *selected = (*selected + 5).min(count.saturating_sub(1)),
                KeyCode::Backspace if picker.reasoning.is_none() => {
                    picker.query.pop();
                    picker.selected = 0;
                }
                KeyCode::Char('u')
                    if key.modifiers == KeyModifiers::CONTROL && picker.reasoning.is_none() =>
                {
                    picker.query.clear();
                    picker.selected = 0;
                }
                KeyCode::Char(character)
                    if picker.reasoning.is_none()
                        && !key.modifiers.intersects(
                            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                        ) =>
                {
                    picker.query.push(character);
                    picker.selected = 0;
                }
                KeyCode::Enter => {
                    let choice = if let Some(model) = &picker.reasoning {
                        model
                            .reasoning_levels
                            .get(picker.selected_level)
                            .map(|level| (model.clone(), Some(level.id.clone())))
                    } else if let Some(catalog) = catalog {
                        let choice = picker
                            .matches(catalog)
                            .get(picker.selected)
                            .map(|model| (*model).clone());
                        choice.and_then(|model| {
                            if model.reasoning_levels.is_empty() {
                                Some((model, None))
                            } else {
                                let preferred = picker
                                    .current
                                    .reasoning_effort
                                    .as_ref()
                                    .or(model.default_reasoning_level.as_ref());
                                picker.selected_level = model
                                    .reasoning_levels
                                    .iter()
                                    .position(|level| Some(&level.id) == preferred)
                                    .unwrap_or(0);
                                picker.reasoning = Some(model);
                                None
                            }
                        })
                    } else {
                        self.models.errors.remove(&picker.working_dir);
                        self.models.request = Some(picker.working_dir.clone());
                        None
                    };
                    if let Some((model, effort)) = choice {
                        let result = match picker.target {
                            PickerTarget::NewThreads => model
                                .settings(effort.as_deref())
                                .map(|settings| self.app.set_new_thread_settings(settings)),
                            PickerTarget::Thread(id) => {
                                self.app.select_thread_model(id, &model, effort.as_deref())
                            }
                        };
                        match result {
                            Ok(()) => return,
                            Err(error) => picker.error = Some(error.to_string()),
                        }
                    }
                }
                _ => {}
            },
            Event::Paste(text) if picker.reasoning.is_none() => {
                picker
                    .query
                    .extend(text.chars().filter(|character| !character.is_control()));
                picker.selected = 0;
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => *selected = selected.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    *selected = (*selected + 1).min(count.saturating_sub(1))
                }
                _ => {}
            },
            _ => {}
        }
        self.models.picker = Some(picker);
    }
}

pub(super) async fn load_models(
    working_dir: PathBuf,
    harness: &impl Harness,
) -> (PathBuf, anyhow::Result<ModelCatalog>) {
    let result = tokio::time::timeout(
        crate::THREAD_LOAD_TIMEOUT,
        harness.list_models(&working_dir),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("model listing timed out")));
    (working_dir, result)
}
