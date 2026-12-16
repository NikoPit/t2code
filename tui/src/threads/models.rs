use std::cmp::Reverse;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use nucleo_matcher::{
    Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
};
use t2code_app::App;
use t2code_harness::{
    HarnessError, HarnessId, HarnessModel, ModelCatalog, ModelSettings, ReasoningEffort,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    effects::Effect,
    keys::{self, Binding, Key},
    overlay::{Outcome, Overlay, OverlayContext},
    toast::Toast,
    wrapping::truncate_with_ellipsis,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PickerModel {
    pub(crate) harness_id: HarnessId,
    pub(crate) harness_name: String,
    pub(crate) model: HarnessModel,
}

pub(crate) struct HarnessCatalogResult {
    pub(crate) harness_id: HarnessId,
    pub(crate) harness_name: String,
    pub(crate) result: anyhow::Result<ModelCatalog>,
}

#[derive(Clone, Copy)]
enum Stage {
    Models { selected: Option<usize> },
    Efforts { model: usize, selected: usize },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ModelPickerTarget {
    #[default]
    NewThread,
    CurrentThread {
        harness_id: HarnessId,
        current_model: Option<String>,
    },
}

#[derive(Default)]
struct Search {
    query: String,
    active: bool,
}

#[derive(Default)]
pub(crate) struct ModelPickerView {
    models: Vec<PickerModel>,
    matcher: Option<Matcher>,
    stage: Option<Stage>,
    model_search: Search,
    effort_search: Search,
    visible_rows: usize,
    pub(crate) loading: bool,
    error: Option<String>,
    harness_errors: Vec<String>,
    target: ModelPickerTarget,
}

/// What a key asks the model picker to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerIntent {
    /// Closes the search field, the effort stage or the whole picker, whichever is open.
    Cancel,
    /// Leaves the effort stage for the model stage, and does nothing on the model stage.
    Back,
    /// Opens the search field.
    Search,
    /// Deletes the last character of the search query.
    SearchPop,
    /// Adds the character the key carries to the search query.
    SearchPush,
    /// Moves the selection by `code`, one of `Up`, `Down`, `PageUp`, `PageDown`, `Home` or
    /// `End`.
    Navigate(KeyCode),
    /// Lists the catalogs again.
    Refresh,
    /// Picks the entry the key numbers, counted from zero, and accepts it.
    PickDigit(usize),
    /// Picks and accepts the selected entry.
    Accept,
}

/// The state a picker binding depends on.
#[derive(Debug, Clone, Copy)]
struct PickerContext {
    /// The search field is open, so keys type into it instead of acting on the list.
    searching: bool,
    /// The catalog holds entries that a key can accept.
    ready: bool,
    /// A catalog failed, so it can be listed again.
    failed: bool,
}

fn searching(context: &PickerContext) -> bool {
    context.searching
}

fn listing(context: &PickerContext) -> bool {
    !context.searching
}

/// A catalog entry can be picked, and no search field is in the way.
fn ready(context: &PickerContext) -> bool {
    !context.searching && context.ready
}

fn failed(context: &PickerContext) -> bool {
    !context.searching && context.failed
}

/// The picker's keys, in priority order.
///
/// Holding a key repeats the search field and the keys that move the selection through the
/// list; every other binding waits for a press.
const PICKER_BINDINGS: &[Binding<PickerIntent, PickerContext>] = &[
    Binding::new(Key::plain(KeyCode::Esc), PickerIntent::Cancel),
    Binding::new(
        Key::Exact(KeyCode::Char('c'), KeyModifiers::CONTROL),
        PickerIntent::Cancel,
    ),
    Binding::new(Key::plain(KeyCode::Up), PickerIntent::Navigate(KeyCode::Up)).repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('p'), KeyModifiers::CONTROL),
        PickerIntent::Navigate(KeyCode::Up),
    )
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('k'), KeyModifiers::CONTROL),
        PickerIntent::Navigate(KeyCode::Up),
    )
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::Char('k')),
        PickerIntent::Navigate(KeyCode::Up),
    )
    .when(listing)
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::Down),
        PickerIntent::Navigate(KeyCode::Down),
    )
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('n'), KeyModifiers::CONTROL),
        PickerIntent::Navigate(KeyCode::Down),
    )
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('j'), KeyModifiers::CONTROL),
        PickerIntent::Navigate(KeyCode::Down),
    )
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::Char('j')),
        PickerIntent::Navigate(KeyCode::Down),
    )
    .when(listing)
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::PageUp),
        PickerIntent::Navigate(KeyCode::PageUp),
    )
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('b'), KeyModifiers::CONTROL),
        PickerIntent::Navigate(KeyCode::PageUp),
    )
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::PageDown),
        PickerIntent::Navigate(KeyCode::PageDown),
    )
    .repeat(),
    Binding::new(
        Key::Exact(KeyCode::Char('f'), KeyModifiers::CONTROL),
        PickerIntent::Navigate(KeyCode::PageDown),
    )
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::Home),
        PickerIntent::Navigate(KeyCode::Home),
    )
    .repeat(),
    Binding::new(
        Key::plain(KeyCode::End),
        PickerIntent::Navigate(KeyCode::End),
    )
    .repeat(),
    // The search field takes the keys the navigation above leaves: typing and deleting.
    Binding::new(Key::plain(KeyCode::Backspace), PickerIntent::SearchPop)
        .when(searching)
        .repeat(),
    Binding::new(Key::Character, PickerIntent::SearchPush)
        .when(searching)
        .repeat(),
    Binding::new(Key::plain(KeyCode::Enter), PickerIntent::Accept).when(searching),
    // The list itself.
    Binding::new(Key::plain(KeyCode::Left), PickerIntent::Back).when(listing),
    Binding::new(Key::plain(KeyCode::Char('h')), PickerIntent::Back).when(listing),
    Binding::new(Key::plain(KeyCode::Char('/')), PickerIntent::Search).when(listing),
    Binding::new(
        Key::Exact(KeyCode::Char('/'), KeyModifiers::SHIFT),
        PickerIntent::Search,
    )
    .when(listing),
    Binding::new(Key::plain(KeyCode::Char('r')), PickerIntent::Refresh).when(failed),
    Binding::new(Key::plain(KeyCode::Enter), PickerIntent::Accept).when(ready),
    Binding::new(Key::plain(KeyCode::Char('1')), PickerIntent::PickDigit(0)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('2')), PickerIntent::PickDigit(1)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('3')), PickerIntent::PickDigit(2)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('4')), PickerIntent::PickDigit(3)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('5')), PickerIntent::PickDigit(4)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('6')), PickerIntent::PickDigit(5)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('7')), PickerIntent::PickDigit(6)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('8')), PickerIntent::PickDigit(7)).when(ready),
    Binding::new(Key::plain(KeyCode::Char('9')), PickerIntent::PickDigit(8)).when(ready),
];

impl ModelPickerView {
    fn find_model(&self, harness_id: Option<&HarnessId>, model_id: &str) -> Option<&PickerModel> {
        if let Some(harness_id) = harness_id.filter(|id| !id.is_empty())
            && let Some(entry) = self
                .models
                .iter()
                .find(|entry| entry.harness_id == *harness_id && entry.model.id == model_id)
        {
            return Some(entry);
        }
        self.models.iter().find(|entry| entry.model.id == model_id)
    }

    pub(crate) fn display_name(&self, harness_id: Option<&HarnessId>, id: &str) -> Option<&str> {
        self.find_model(harness_id, id)
            .map(|entry| entry.model.display_name.as_str())
    }

    pub(crate) fn is_open(&self) -> bool {
        self.stage.is_some()
    }

    /// Marks the catalog as loading and returns the effect that lists it again.
    pub(crate) fn request_refresh(&mut self) -> Effect {
        self.loading = true;
        self.error = None;
        self.harness_errors.clear();
        Effect::RefreshModels
    }

    /// Shows the picker and returns the effect that lists the catalog when it is still empty.
    pub(crate) fn open(
        &mut self,
        harness_id: Option<&HarnessId>,
        settings: &ModelSettings,
        target: ModelPickerTarget,
    ) -> Vec<Effect> {
        self.target = target;
        self.model_search = Search::default();
        self.effort_search = Search::default();
        let selected = self.initial_model_index(harness_id, settings);
        self.stage = Some(Stage::Models { selected });
        if self.models.is_empty() && !self.loading {
            return vec![self.request_refresh()];
        }
        Vec::new()
    }

    /// Merges per-harness model catalog results into the picker.
    ///
    /// If at least one harness returns models, those models are displayed and any per-harness
    /// failures are recorded as non-blocking notices. When `app.new_thread_settings()` has no
    /// model yet, the first non-empty catalog initializes both the default harness and settings.
    pub(crate) fn apply_catalogs(&mut self, results: Vec<HarnessCatalogResult>, app: &mut App) {
        self.loading = false;
        let total = results.len();
        let mut models = Vec::new();
        let mut errors = Vec::new();
        let mut single_error = None;
        let mut default_selection = None;
        let mut cached_harness_failed = false;
        let mut any_ok = false;
        let mut any_not_installed = false;

        for entry in results {
            match entry.result {
                Ok(catalog) if !catalog.models.is_empty() => {
                    any_ok = true;
                    if default_selection.is_none() {
                        default_selection =
                            Some((entry.harness_id.clone(), catalog.default_settings));
                    }
                    for model in catalog.models {
                        models.push(PickerModel {
                            harness_id: entry.harness_id.clone(),
                            harness_name: entry.harness_name.clone(),
                            model,
                        });
                    }
                }
                Ok(_) => {
                    any_ok = true;
                }
                Err(error) if HarnessError::is_not_installed(&error) => {
                    any_not_installed = true;
                }
                Err(error) => {
                    if app.new_thread_harness_id() == Some(&entry.harness_id) {
                        cached_harness_failed = true;
                    }
                    if total == 1 {
                        single_error = Some(format!("{error:#}"));
                    }
                    errors.push(format!("{}: {error:#}", entry.harness_name));
                }
            }
        }

        if !models.is_empty() {
            self.models = models;
            self.error = None;
            self.harness_errors = errors;
            self.sync_new_thread_model(app, default_selection, cached_harness_failed);
            if self.is_open() {
                let (harness_id, settings) = match &self.target {
                    ModelPickerTarget::NewThread => {
                        (app.new_thread_harness_id(), app.new_thread_settings())
                    }
                    ModelPickerTarget::CurrentThread { harness_id, .. } => {
                        (Some(harness_id), app.focused_model_settings())
                    }
                };
                self.stage = Some(Stage::Models {
                    selected: self.initial_model_index(harness_id, settings),
                });
                self.reconcile_selection();
            }
        } else {
            self.harness_errors.clear();
            self.error = if let Some(error) = single_error {
                Some(format!("Could not load models: {error}"))
            } else if !errors.is_empty() {
                Some(format!("Could not load models: {}", errors.join("; ")))
            } else if !any_ok && any_not_installed {
                Some("No harnesses installed".to_owned())
            } else {
                Some("No models available".to_owned())
            };
        }
    }

    fn sync_new_thread_model(
        &self,
        app: &mut App,
        default_selection: Option<(HarnessId, ModelSettings)>,
        cached_harness_failed: bool,
    ) {
        let Some((default_harness_id, default_settings)) = default_selection else {
            return;
        };
        if let (Some(harness_id), Some(model_id)) = (
            app.new_thread_harness_id(),
            app.new_thread_settings().model.as_deref(),
        ) {
            if let Some(entry) = self
                .models
                .iter()
                .find(|entry| entry.harness_id == *harness_id && entry.model.id == model_id)
            {
                if let Some(effort) = app.new_thread_settings().reasoning_effort.as_deref() {
                    let valid = if entry.model.reasoning_efforts.is_empty() {
                        effort == entry.model.default_reasoning_effort
                    } else {
                        entry
                            .model
                            .reasoning_efforts
                            .iter()
                            .any(|option| option.effort == effort)
                    };
                    if !valid {
                        let fallback_effort = (entry.model.default_reasoning_effort != "default")
                            .then(|| entry.model.default_reasoning_effort.clone());
                        app.set_new_thread_settings(ModelSettings {
                            model: Some(entry.model.id.clone()),
                            reasoning_effort: fallback_effort,
                        });
                    }
                }
                return;
            }
            if cached_harness_failed {
                return;
            }
        }
        app.set_new_thread_harness(Some(default_harness_id));
        app.set_new_thread_settings(default_settings);
    }

    /// Returns `true` if the model at `index` can be selected for the current picker target.
    ///
    /// All models are selectable for new threads; for an existing thread, only models belonging
    /// to that thread's harness are enabled.
    fn is_model_enabled(&self, index: usize) -> bool {
        match &self.target {
            ModelPickerTarget::NewThread => index < self.models.len(),
            ModelPickerTarget::CurrentThread { harness_id, .. } => self
                .models
                .get(index)
                .is_some_and(|entry| entry.harness_id == *harness_id),
        }
    }

    fn initial_model_index(
        &self,
        harness_id: Option<&HarnessId>,
        settings: &ModelSettings,
    ) -> Option<usize> {
        match &self.target {
            ModelPickerTarget::NewThread => {
                if let Some(model_id) = settings.model.as_deref() {
                    if let Some(harness_id) = harness_id.filter(|id| !id.is_empty())
                        && let Some(index) = self.models.iter().position(|entry| {
                            entry.harness_id == *harness_id && entry.model.id == model_id
                        })
                    {
                        return Some(index);
                    }
                    if let Some(index) = self
                        .models
                        .iter()
                        .position(|entry| entry.model.id == model_id)
                    {
                        return Some(index);
                    }
                }
                if let Some(harness_id) = harness_id.filter(|id| !id.is_empty())
                    && let Some(index) = self
                        .models
                        .iter()
                        .position(|entry| entry.harness_id == *harness_id)
                {
                    return Some(index);
                }
                (!self.models.is_empty()).then_some(0)
            }
            ModelPickerTarget::CurrentThread {
                harness_id,
                current_model,
            } => {
                if let Some(model_id) = settings.model.as_deref()
                    && let Some(index) = self.models.iter().position(|entry| {
                        entry.harness_id == *harness_id && entry.model.id == model_id
                    })
                {
                    return Some(index);
                }
                if let Some(current_model) = current_model.as_deref()
                    && let Some(index) = self.models.iter().position(|entry| {
                        entry.harness_id == *harness_id
                            && (entry.model.id == current_model
                                || entry.model.display_name == current_model)
                    })
                {
                    return Some(index);
                }
                self.models
                    .iter()
                    .position(|entry| entry.harness_id == *harness_id)
            }
        }
    }

    fn efforts(&self, model: usize) -> Vec<ReasoningEffort> {
        let model = &self.models[model].model;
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

    fn visible_indices(&mut self) -> Vec<usize> {
        let query = self.search().query.clone();
        if query.is_empty() {
            return match self.stage {
                Some(Stage::Models { .. }) => (0..self.models.len()).collect(),
                Some(Stage::Efforts { model, .. }) => (0..self.efforts(model).len()).collect(),
                None => Vec::new(),
            };
        }
        let pattern = Pattern::new(
            &query,
            CaseMatching::Ignore,
            Normalization::Never,
            AtomKind::Fuzzy,
        );
        let efforts = match self.stage {
            Some(Stage::Efforts { model, .. }) => Some(self.efforts(model)),
            _ => None,
        };
        let matcher = self.matcher.get_or_insert_with(Matcher::default);
        let mut buffer = Vec::new();
        let mut matches: Vec<_> = match self.stage {
            Some(Stage::Models { .. }) => self
                .models
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    [&entry.model.display_name, &entry.model.id]
                        .into_iter()
                        .filter_map(|name| {
                            let candidate = format!("{} {name}", entry.harness_name);
                            pattern.score(Utf32Str::new(&candidate, &mut buffer), matcher)
                        })
                        .max()
                        .map(|score| (index, score))
                })
                .collect(),
            Some(Stage::Efforts { .. }) => efforts
                .as_deref()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .filter_map(|(index, option)| {
                    pattern
                        .score(Utf32Str::new(&option.effort, &mut buffer), matcher)
                        .map(|score| (index, score))
                })
                .collect(),
            None => Vec::new(),
        };
        matches.sort_by_key(|(_, score)| Reverse(*score));
        matches.into_iter().map(|(index, _)| index).collect()
    }

    fn selectable_indices(&mut self) -> Vec<usize> {
        match self.stage {
            Some(Stage::Models { .. }) => self
                .visible_indices()
                .into_iter()
                .filter(|&index| self.is_model_enabled(index))
                .collect(),
            Some(Stage::Efforts { .. }) => self.visible_indices(),
            None => Vec::new(),
        }
    }

    fn reconcile_selection(&mut self) {
        let selectable = self.selectable_indices();
        match self.stage.as_mut() {
            Some(Stage::Models { selected })
                if selected.is_none_or(|index| !selectable.contains(&index)) =>
            {
                *selected = selectable.first().copied();
            }
            Some(Stage::Efforts { selected, .. }) if !selectable.contains(selected) => {
                *selected = selectable.first().copied().unwrap_or(0);
            }
            _ => {}
        }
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
            Some(Stage::Efforts { model, .. }) => Some(Stage::Models {
                selected: Some(model),
            }),
            _ => None,
        };
        self.reconcile_selection();
    }

    /// The state the picker's bindings read.
    fn context(&self) -> PickerContext {
        PickerContext {
            searching: self.search().active,
            ready: !self.loading && !self.models.is_empty(),
            failed: self.error.is_some() || !self.harness_errors.is_empty(),
        }
    }

    /// Moves the selection for `code`, one of the keys [`navigate_selection`] understands.
    ///
    /// Nothing moves while the catalog is being listed again or holds nothing to move
    /// through.
    fn navigate(&mut self, code: KeyCode) {
        if self.loading {
            return;
        }
        let selectable = self.selectable_indices();
        if selectable.is_empty() {
            return;
        }
        let page_size = self.visible_rows.max(1);
        match self.stage.as_mut() {
            Some(Stage::Models { selected }) => {
                if let Some(next) = navigate_selection(&selectable, *selected, code, page_size) {
                    *selected = Some(next);
                }
            }
            Some(Stage::Efforts { selected, .. }) => {
                if let Some(next) =
                    navigate_selection(&selectable, Some(*selected), code, page_size)
                {
                    *selected = next;
                }
            }
            None => {}
        }
    }

    /// Picks the entry the key numbers and accepts it when the stage has one.
    fn pick_number(&mut self, index: usize, app: &mut App) -> Vec<Effect> {
        match self.stage {
            Some(Stage::Models { .. })
                if index < self.models.len() && self.is_model_enabled(index) =>
            {
                self.stage = Some(Stage::Models {
                    selected: Some(index),
                });
                self.accept(app)
            }
            Some(Stage::Efforts { model, .. }) if index < self.efforts(model).len() => {
                self.stage = Some(Stage::Efforts {
                    model,
                    selected: index,
                });
                self.accept(app)
            }
            _ => Vec::new(),
        }
    }

    /// Applies the intent a key on the picker carries.
    fn apply_intent(&mut self, intent: PickerIntent, key: KeyEvent, app: &mut App) -> Vec<Effect> {
        match intent {
            PickerIntent::Cancel => {
                self.cancel();
                Vec::new()
            }
            PickerIntent::Back => {
                if matches!(self.stage, Some(Stage::Efforts { .. })) {
                    self.go_back();
                }
                Vec::new()
            }
            PickerIntent::Search => {
                self.search_mut().active = true;
                Vec::new()
            }
            PickerIntent::SearchPop => {
                self.search_mut().query.pop();
                self.reconcile_selection();
                Vec::new()
            }
            PickerIntent::SearchPush => {
                if let KeyCode::Char(ch) = key.code {
                    self.search_mut().query.push(ch);
                    self.reconcile_selection();
                }
                Vec::new()
            }
            PickerIntent::Navigate(code) => {
                self.navigate(code);
                Vec::new()
            }
            PickerIntent::Refresh => vec![self.request_refresh()],
            PickerIntent::Accept => self.accept(app),
            PickerIntent::PickDigit(index) => self.pick_number(index, app),
        }
    }

    /// Applies `event` to the picker and returns the effects the loop has to perform.
    pub(crate) fn handle_event(&mut self, event: Event, app: &mut App) -> Vec<Effect> {
        match event {
            Event::Key(key) => {
                let context = self.context();
                match keys::resolve(PICKER_BINDINGS, key, &context) {
                    Some(intent) => self.apply_intent(intent, key, app),
                    // The picker owns every key while it is open, so the screen below never
                    // sees what its own bindings leave.
                    None => Vec::new(),
                }
            }
            Event::Paste(text) if self.search().active => {
                self.search_mut()
                    .query
                    .extend(text.chars().filter(|ch| !ch.is_control()));
                self.reconcile_selection();
                Vec::new()
            }
            Event::Mouse(mouse) if mouse.modifiers.is_empty() => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => self.navigate(KeyCode::Up),
                    MouseEventKind::ScrollDown => self.navigate(KeyCode::Down),
                    _ => {}
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn accept(&mut self, app: &mut App) -> Vec<Effect> {
        if self.loading || self.error.is_some() {
            return Vec::new();
        }
        if self.visible_indices().is_empty() {
            self.go_back();
            return Vec::new();
        }
        match self.stage {
            Some(Stage::Models { selected }) => {
                let Some(model) = selected else {
                    return Vec::new();
                };
                if !self.is_model_enabled(model) {
                    return Vec::new();
                }
                let efforts = self.efforts(model);
                if efforts.len() == 1 && !matches!(efforts[0].effort.as_str(), "max" | "ultra") {
                    return self.apply_selection(model, &efforts[0].effort, app);
                }
                let (current_harness, current) = match &self.target {
                    ModelPickerTarget::NewThread => {
                        (app.new_thread_harness_id(), app.new_thread_settings())
                    }
                    ModelPickerTarget::CurrentThread { harness_id, .. } => {
                        (Some(harness_id), app.focused_model_settings())
                    }
                };
                let entry = &self.models[model];
                let same_model = Some(&entry.model.id) == current.model.as_ref()
                    && current_harness.is_none_or(|id| *id == entry.harness_id);
                let effort = if same_model {
                    current
                        .reasoning_effort
                        .as_deref()
                        .unwrap_or(&entry.model.default_reasoning_effort)
                } else {
                    &entry.model.default_reasoning_effort
                };
                let selected = efforts
                    .iter()
                    .position(|option| option.effort == effort)
                    .or_else(|| {
                        efforts.iter().position(|option| {
                            option.effort == entry.model.default_reasoning_effort
                        })
                    })
                    .unwrap_or(0);
                self.stage = Some(Stage::Efforts { model, selected });
                self.effort_search = Search::default();
                Vec::new()
            }
            Some(Stage::Efforts { model, selected }) => {
                self.apply_selection(model, &self.efforts(model)[selected].effort, app)
            }
            None => Vec::new(),
        }
    }

    /// Records the chosen model and returns a toast effect when saving it failed.
    fn apply_selection(&mut self, model: usize, effort: &str, app: &mut App) -> Vec<Effect> {
        let entry = &self.models[model];
        let settings = ModelSettings {
            model: Some(entry.model.id.clone()),
            reasoning_effort: (effort != "default").then(|| effort.to_owned()),
        };
        let mut effects = Vec::new();
        match &self.target {
            ModelPickerTarget::NewThread => {
                if let Err(error) =
                    app.save_new_thread_model(Some(entry.harness_id.clone()), settings)
                {
                    effects.push(Effect::Toast(Toast::error(format!(
                        "Could not save model selection: {error:#}"
                    ))));
                }
            }
            ModelPickerTarget::CurrentThread { .. } => app.set_focused_model_settings(settings),
        }
        self.stage = None;
        effects
    }

    pub(super) fn footer(
        &self,
        harness_id: Option<&HarnessId>,
        settings: &ModelSettings,
    ) -> Line<'static> {
        let label = if self.loading {
            "Loading models".to_owned()
        } else {
            let model = settings
                .model
                .as_deref()
                .and_then(|id| self.find_model(harness_id, id))
                .map(|entry| entry.model.display_name.as_str())
                .or(settings.model.as_deref())
                .unwrap_or("default");
            let effort = settings.reasoning_effort.as_deref().unwrap_or("default");
            format!("{model} {effort}")
        };
        let muted = Style::default().fg(Color::DarkGray);
        Line::from(vec![
            Span::styled(label, Style::default().fg(Color::White)),
            Span::styled(" [", muted),
            Span::styled("m", muted.add_modifier(Modifier::BOLD)),
            Span::styled("]", muted),
        ])
    }

    pub(crate) fn draw(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let visible = self.visible_indices();
        let Some(stage) = self.stage else { return };
        let rows = match stage {
            Stage::Models { .. } => visible.len(),
            Stage::Efforts { model, .. } => self.efforts(model).len(),
        };
        let width = area.width.min(76);
        let show_search = self.search().active;
        let show_harness_errors =
            !self.loading && self.error.is_none() && !self.harness_errors.is_empty();
        let height = area.height.min(
            (rows.max(1) + 2 + usize::from(show_harness_errors) + usize::from(show_search))
                .min(u16::MAX as usize) as u16,
        );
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
            Constraint::Length(u16::from(show_harness_errors)),
            Constraint::Length(u16::from(show_search)),
        ])
        .split(inner);
        self.visible_rows = areas[0].height as usize;
        let (items, selected) = match stage {
            Stage::Models { selected } => {
                let row_width = usize::from(areas[0].width).saturating_sub(2);
                let selected = selected
                    .filter(|&index| self.is_model_enabled(index))
                    .and_then(|sel| visible.iter().position(|&index| index == sel));
                let items = visible
                    .iter()
                    .enumerate()
                    .map(|(row, &index)| {
                        let entry = &self.models[index];
                        let harness = format!("({})", entry.harness_name);
                        let harness_width = harness.width();
                        let name_width = row_width.saturating_sub(harness_width + 1);
                        let name =
                            truncate_with_ellipsis(&entry.model.display_name, name_width as u16);
                        let padding =
                            " ".repeat(row_width.saturating_sub(name.width() + harness_width));
                        let name_style = match (self.is_model_enabled(index), selected) {
                            (false, _) => Style::default().fg(Color::DarkGray),
                            (true, Some(selected)) if selected == row => Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                            (true, _) => Style::default().fg(Color::White),
                        };
                        let harness_style = if selected == Some(row) {
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::DarkGray)
                        };
                        ListItem::new(Line::from(vec![
                            Span::styled(name, name_style),
                            Span::raw(padding),
                            Span::styled(harness, harness_style),
                        ]))
                    })
                    .collect::<Vec<_>>();
                (items, selected)
            }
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
                        let style = if index == selected {
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        ListItem::new(Span::styled(label, style))
                    })
                    .collect();
                (items, visible.iter().position(|&index| index == selected))
            }
        };
        if show_harness_errors {
            let notice = self.harness_errors.join("; ");
            frame.render_widget(
                Paragraph::new(notice).style(Style::default().fg(Color::Red)),
                areas[1],
            );
        }
        if show_search {
            super::draw_search_prompt(frame, areas[2], &self.search().query);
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
            let list = List::new(items).highlight_symbol(Line::from(Span::styled(
                "› ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            frame.render_stateful_widget(
                list,
                areas[0],
                &mut ListState::default().with_selected(selected),
            );
        }
    }
}

/// The picker for the model and reasoning effort of a new or the open thread.
///
/// It is drawn centred over the whole frame and owns every event while it is open, so the
/// screen below it never acts on a key it binds.
pub(crate) struct ModelPickerOverlay;

impl Overlay for ModelPickerOverlay {
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome {
        let effects = ctx.threads.models.handle_event(event.clone(), ctx.app);
        ctx.effects.extend(effects);
        Outcome::Consumed
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect, ctx: &mut OverlayContext<'_>) {
        ctx.threads.models.draw(frame, area);
    }
}

fn navigate_selection(
    selectable: &[usize],
    current: Option<usize>,
    code: KeyCode,
    page_size: usize,
) -> Option<usize> {
    let position = current
        .and_then(|sel| selectable.iter().position(|&index| index == sel))
        .unwrap_or(0);
    let next = match code {
        KeyCode::Up => selectable[(position + selectable.len() - 1) % selectable.len()],
        KeyCode::Down => selectable[(position + 1) % selectable.len()],
        KeyCode::PageUp => selectable[position.saturating_sub(page_size)],
        KeyCode::PageDown => {
            selectable[position.saturating_add(page_size).min(selectable.len() - 1)]
        }
        KeyCode::Home => selectable[0],
        KeyCode::End => *selectable.last()?,
        _ => return None,
    };
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        HarnessDescriptor, Screen, Tui,
        test_support::{dispatch, key, mouse_scroll, test_harnesses, test_refresh_results},
    };
    use std::sync::Arc;

    use crossterm::event::{KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_harness::{Harness, HarnessRegistry, HarnessThread, test_support::TestHarness};

    async fn ui_with_models(harness: &TestHarness) -> Tui {
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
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
        ui.threads.models.apply_catalogs(
            vec![HarnessCatalogResult {
                harness_id: HarnessId::from("test"),
                harness_name: "Test".to_owned(),
                result: Ok(catalog),
            }],
            &mut ui.app,
        );
        ui
    }

    fn multi_harness_setup() -> (Arc<TestHarness>, Arc<TestHarness>, HarnessRegistry, Tui) {
        let codex = Arc::new(TestHarness {
            harness_id: Some("codex"),
            harness_display_name: Some("Codex"),
            model_catalog: Some(ModelCatalog {
                models: vec![
                    HarnessModel {
                        id: "gpt-5".to_owned(),
                        display_name: "GPT-5".to_owned(),
                        reasoning_efforts: ["low", "high"]
                            .into_iter()
                            .map(|effort| ReasoningEffort {
                                effort: effort.to_owned(),
                                description: format!("{effort} reasoning"),
                            })
                            .collect(),
                        default_reasoning_effort: "low".to_owned(),
                    },
                    HarnessModel {
                        id: "gpt-5-mini".to_owned(),
                        display_name: "GPT-5 Mini".to_owned(),
                        reasoning_efforts: ["medium", "high"]
                            .into_iter()
                            .map(|effort| ReasoningEffort {
                                effort: effort.to_owned(),
                                description: format!("{effort} reasoning"),
                            })
                            .collect(),
                        default_reasoning_effort: "medium".to_owned(),
                    },
                ],
                default_settings: ModelSettings {
                    model: Some("gpt-5".to_owned()),
                    reasoning_effort: Some("low".to_owned()),
                },
            }),
            created_thread: Some(HarnessThread {
                id: "codex-thread".to_owned(),
                harness_id: HarnessId::from("codex"),
                updated_at: None,
                name: Some("Codex Thread".to_owned()),
                preview: String::new(),
                working_dir: Some(std::env::temp_dir()),
                model: "GPT-5".to_owned(),
                reasoning_effort: "low".to_owned(),
            }),
            ..TestHarness::default()
        });
        let antigravity = Arc::new(TestHarness {
            harness_id: Some("antigravity"),
            harness_display_name: Some("Antigravity"),
            model_catalog: Some(ModelCatalog {
                models: vec![
                    HarnessModel {
                        id: "gemini-3-pro".to_owned(),
                        display_name: "Gemini 3 Pro".to_owned(),
                        reasoning_efforts: ["low", "high"]
                            .into_iter()
                            .map(|effort| ReasoningEffort {
                                effort: effort.to_owned(),
                                description: format!("{effort} reasoning"),
                            })
                            .collect(),
                        default_reasoning_effort: "high".to_owned(),
                    },
                    HarnessModel {
                        id: "gemini-3-flash".to_owned(),
                        display_name: "Gemini 3 Flash".to_owned(),
                        reasoning_efforts: vec![ReasoningEffort {
                            effort: "low".to_owned(),
                            description: "fast".to_owned(),
                        }],
                        default_reasoning_effort: "low".to_owned(),
                    },
                ],
                default_settings: ModelSettings {
                    model: Some("gemini-3-pro".to_owned()),
                    reasoning_effort: Some("high".to_owned()),
                },
            }),
            created_thread: Some(HarnessThread {
                id: "agy-thread".to_owned(),
                harness_id: HarnessId::from("antigravity"),
                updated_at: None,
                name: Some("Antigravity Thread".to_owned()),
                preview: String::new(),
                working_dir: Some(std::env::temp_dir()),
                model: "Gemini 3 Pro".to_owned(),
                reasoning_effort: "high".to_owned(),
            }),
            ..TestHarness::default()
        });
        let registry = HarnessRegistry::new(vec![codex.clone(), antigravity.clone()]);
        let mut ui = Tui::new(
            std::env::temp_dir(),
            vec![
                HarnessDescriptor::new("codex", "Codex"),
                HarnessDescriptor::new("antigravity", "Antigravity"),
            ],
            t2code_app::Config::default(),
        );
        ui.threads.models.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(codex.model_catalog.clone().unwrap()),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Ok(antigravity.model_catalog.clone().unwrap()),
                },
            ],
            &mut ui.app,
        );
        (codex, antigravity, registry, ui)
    }

    #[tokio::test]
    async fn model_command_opens_picker_for_the_current_conversation() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        ui.app
            .apply_thread_refresh_results(test_refresh_results(Ok(vec![
                t2code_harness::test_support::test_thread(),
            ])));
        ui.app.open_loaded_thread(
            t2code_harness::test_support::test_thread(),
            t2code_harness::LoadedThread::default(),
        );
        ui.screen = Screen::Conversation;

        for character in "/model".chars() {
            dispatch(&mut ui, key(KeyCode::Char(character)), &harness).await;
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        assert!(ui.threads.models.is_open());
        assert!(render(&mut ui, 100, 14).contains("Test model"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            ui.app.focused_model_settings().model.as_deref(),
            Some("test-model")
        );
        assert!(render(&mut ui, 100, 14).contains("Test model low"));
    }

    #[tokio::test]
    async fn new_thread_picker_allows_selecting_models_from_all_harnesses() {
        let (codex, antigravity, harnesses, mut ui) = multi_harness_setup();
        assert!(render(&mut ui, 100, 14).contains("GPT-5 low [m]"));

        dispatch(&mut ui, key(KeyCode::Char('m')), &harnesses).await;
        let text = render(&mut ui, 100, 14);
        assert!(text.contains("GPT-5 "));
        assert!(text.contains("GPT-5 Mini"));
        assert!(text.contains("Gemini 3 Pro"));
        assert!(text.contains("Gemini 3 Flash"));
        assert!(text.contains("(Codex)"));
        assert!(text.contains("(Antigravity)"));

        // Select Antigravity Gemini 3 Pro -> high effort
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            ui.app.new_thread_harness_id().map(HarnessId::as_str),
            Some("antigravity")
        );
        assert_eq!(
            ui.app.new_thread_settings().model.as_deref(),
            Some("gemini-3-pro")
        );
        assert!(render(&mut ui, 100, 14).contains("Gemini 3 Pro high [m]"));

        // Creating a new thread dispatches to Antigravity, not Codex
        dispatch(&mut ui, key(KeyCode::Char('n')), &harnesses).await;
        assert_eq!(ui.screen, Screen::Conversation);
        assert!(codex.created_settings.lock().unwrap().is_empty());
        assert_eq!(antigravity.created_settings.lock().unwrap().len(), 1);
        assert!(render(&mut ui, 100, 14).contains("Gemini 3 Pro high"));
    }

    #[tokio::test]
    async fn existing_thread_model_picker_greys_out_and_blocks_other_harness_models() {
        let (_codex, _antigravity, harnesses, mut ui) = multi_harness_setup();

        // Open an existing Antigravity thread
        let agy_thread = HarnessThread {
            id: "agy-existing".to_owned(),
            harness_id: HarnessId::from("antigravity"),
            updated_at: None,
            name: Some("Existing AGY".to_owned()),
            preview: String::new(),
            working_dir: Some(std::env::temp_dir()),
            model: "Gemini 3 Pro".to_owned(),
            reasoning_effort: "high".to_owned(),
        };
        ui.app
            .apply_thread_refresh_results(vec![t2code_app::threads::HarnessThreadListResult {
                harness_id: HarnessId::from("antigravity"),
                display_name: "Antigravity".to_owned(),
                result: Ok(vec![agy_thread.clone()]),
            }]);
        ui.app
            .open_loaded_thread(agy_thread, t2code_harness::LoadedThread::default());
        ui.screen = Screen::Conversation;

        // Open /model
        for character in "/model".chars() {
            dispatch(&mut ui, key(KeyCode::Char(character)), &harnesses).await;
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        assert!(ui.threads.models.is_open());

        // Selection starts on Antigravity Gemini 3 Pro (index 2), NOT Codex (index 0)
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(2) })
        ));

        // Render and verify Codex models are visible AND styled DarkGray (greyed out)
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..14)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let codex_row = rows.iter().position(|row| row.contains("(Codex)")).unwrap() as u16;
        let codex_col = rows[codex_row as usize].find("GPT-5").unwrap() as u16;
        assert_eq!(buffer[(codex_col, codex_row)].fg, Color::DarkGray);

        let agy_row = rows
            .iter()
            .position(|row| row.contains("(Antigravity)"))
            .unwrap() as u16;
        let agy_col = rows[agy_row as usize].find("Gemini 3 Pro").unwrap() as u16;
        assert_eq!(buffer[(agy_col, agy_row)].fg, Color::White);
        assert!(buffer[(agy_col, agy_row)].modifier.contains(Modifier::BOLD));

        // Pressing '1' (Codex GPT-5, greyed out) must do nothing
        dispatch(&mut ui, key(KeyCode::Char('1')), &harnesses).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(2) })
        ));

        // Down/Up wraps only among Antigravity models (indices 2 and 3), skipping Codex (0 and 1)
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(3) })
        ));
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(2) })
        ));
        dispatch(&mut ui, key(KeyCode::Up), &harnesses).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(3) })
        ));

        // Searching for "Codex" shows greyed-out Codex models with no selection, and Enter does nothing
        dispatch(&mut ui, key(KeyCode::Char('/')), &harnesses).await;
        for ch in "Codex".chars() {
            dispatch(&mut ui, key(KeyCode::Char(ch)), &harnesses).await;
        }
        assert_eq!(ui.threads.models.visible_indices(), [0, 1]);
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: None })
        ));
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        assert!(ui.threads.models.is_open());
        assert_eq!(ui.app.focused_model_settings().model, None);

        // Esc clears search and restores selection to an enabled Antigravity model
        dispatch(&mut ui, key(KeyCode::Esc), &harnesses).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(2) })
        ));

        // Selecting Antigravity Gemini 3 Flash (index 3, single effort) updates the focused thread
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            ui.app.focused_model_settings().model.as_deref(),
            Some("gemini-3-flash")
        );
        assert!(render(&mut ui, 100, 14).contains("Gemini 3 Flash low"));

        // Returning to Threads screen re-enables models from all harnesses for new threads
        dispatch(&mut ui, key(KeyCode::Left), &harnesses).await;
        assert_eq!(ui.screen, Screen::Threads);
        dispatch(&mut ui, key(KeyCode::Char('m')), &harnesses).await;
        assert!(ui.threads.models.is_model_enabled(0));
        assert!(ui.threads.models.is_model_enabled(2));
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..14)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let agy_row = rows
            .iter()
            .position(|row| row.contains("(Antigravity)"))
            .unwrap() as u16;
        let agy_col = rows[agy_row as usize].find("Gemini 3 Pro").unwrap() as u16;
        assert_ne!(buffer[(agy_col, agy_row)].fg, Color::DarkGray);
    }

    #[tokio::test]
    async fn model_picker_right_aligns_the_harness_behind_each_model() {
        let (_codex, _antigravity, harnesses, mut ui) = multi_harness_setup();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harnesses).await;
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..14)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let model_rows = rows
            .iter()
            .filter(|row| row.contains("(Codex)") || row.contains("(Antigravity)"))
            .collect::<Vec<_>>();
        assert_eq!(model_rows.len(), 4, "rows: {rows:?}");

        // The harness trails its model in grey at a shared right edge.
        let ends = model_rows
            .iter()
            .map(|row| row.trim_end().chars().count())
            .collect::<Vec<_>>();
        assert!(
            ends.windows(2).all(|pair| pair[0] == pair[1]),
            "rows: {model_rows:?}"
        );
        for row in &model_rows {
            assert!(!row.contains("Codex GPT-5"), "row: {row:?}");
            assert!(!row.contains("Antigravity Gemini"), "row: {row:?}");
        }

        let harness_row = rows
            .iter()
            .position(|row| row.contains("GPT-5 Mini"))
            .unwrap() as u16;
        let harness_col = rows[usize::from(harness_row)].find("(Codex)").unwrap() as u16;
        assert_eq!(buffer[(harness_col, harness_row)].fg, Color::DarkGray);
        assert!(
            !buffer[(harness_col, harness_row)]
                .modifier
                .contains(Modifier::BOLD)
        );

        // The selected row bolds its model name and harness without recolouring the harness.
        let selected_row = rows
            .iter()
            .position(|row| row.contains("›") && row.contains("(Codex)"))
            .unwrap() as u16;
        let selected_harness_col = rows[usize::from(selected_row)].find("(Codex)").unwrap() as u16;
        let name_col = rows[usize::from(selected_row)].find("GPT-5").unwrap() as u16;
        assert_eq!(buffer[(name_col, selected_row)].fg, Color::White);
        assert!(
            buffer[(name_col, selected_row)]
                .modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(
            buffer[(selected_harness_col, selected_row)].fg,
            Color::DarkGray
        );
        assert!(
            buffer[(selected_harness_col, selected_row)]
                .modifier
                .contains(Modifier::BOLD)
        );
    }

    #[tokio::test]
    async fn partial_catalog_failure_still_shows_available_harness_models() {
        let (codex, _antigravity, harnesses, mut ui) = multi_harness_setup();
        ui.app.set_new_thread_harness(None);
        ui.app.set_new_thread_settings(ModelSettings::default());
        ui.threads.models.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(codex.model_catalog.clone().unwrap()),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Err(anyhow::anyhow!("Authentication required")),
                },
            ],
            &mut ui.app,
        );
        dispatch(&mut ui, key(KeyCode::Char('m')), &harnesses).await;
        let text = render(&mut ui, 100, 14);
        assert!(text.contains("GPT-5"));
        assert!(text.contains("Antigravity: Authentication required"));
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(
            ui.app.new_thread_harness_id().map(HarnessId::as_str),
            Some("codex")
        );
    }

    fn render(ui: &mut Tui, width: u16, height: u16) -> String {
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

    fn assert_selection_style(ui: &mut Tui) {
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
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        assert!(render(&mut ui, 100, 14).contains("Test model low [m]"));
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        let text = render(&mut ui, 100, 14);
        assert!(!text.contains("Choose a model"));
        assert!(!text.contains("Enter Confirm"));
        assert!(text.contains("[m]"));
        assert!(text.contains("Test model"));
        assert!(text.contains("Other model"));
        assert_selection_style(&mut ui);
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        let text = render(&mut ui, 100, 14);
        assert!(!text.contains("reasoning effort"));
        assert!(!text.contains("Enter Confirm"));
        assert!(text.contains("› medium"));
        assert!(text.contains("medium  medium reasoning"));
        assert!(text.contains("high    high reasoning"));
        assert!(text.contains("Test model low [m]"));
        assert_selection_style(&mut ui);
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert!(render(&mut ui, 100, 14).contains("Other model high [m]"));

        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        assert_eq!(ui.screen, Screen::Conversation);
        assert!(
            ui.app
                .submit_prompt("hello".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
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

    #[tokio::test]
    async fn popup_captures_shortcuts_and_escape_keeps_the_previous_selection() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        let previous = ui.app.new_thread_settings().clone();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        let worktree_mode = ui.app.worktree_mode();
        for code in ['n', 'a', 'w'] {
            dispatch(&mut ui, key(KeyCode::Char(code)), &harness).await;
        }
        assert!(harness.created_settings.lock().unwrap().is_empty());
        assert!(ui.threads.pending_archive.is_none());
        assert_eq!(ui.app.worktree_mode(), worktree_mode);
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
        assert!(render(&mut ui, 100, 14).contains("Other model"));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.threads.models.is_open());
        assert_eq!(*ui.app.new_thread_settings(), previous);
    }

    #[tokio::test]
    async fn loading_and_failed_catalogs_can_be_cancelled_and_retried() {
        let harness = TestHarness::default();
        let mut ui = Tui::new(
            std::env::temp_dir(),
            test_harnesses(),
            t2code_app::Config::default(),
        );
        // Mark the catalog as loading without performing the listing it asks for.
        let _ = ui.threads.models.request_refresh();
        dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
        assert!(harness.created_settings.lock().unwrap().is_empty());
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        assert!(render(&mut ui, 100, 14).contains("Loading models..."));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        ui.threads.models.apply_catalogs(
            vec![HarnessCatalogResult {
                harness_id: HarnessId::from("test"),
                harness_name: "Test".to_owned(),
                result: Err(anyhow::anyhow!("catalog unavailable")),
            }],
            &mut ui.app,
        );
        let text = render(&mut ui, 100, 14);
        assert!(text.contains("catalog unavailable"));
        assert!(!text.contains("r Retry"));
        dispatch(&mut ui, key(KeyCode::Char('r')), &harness).await;
        let text = render(&mut ui, 100, 14);
        assert!(!text.contains("catalog unavailable"));
        assert!(text.contains("Test model"));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert!(!ui.threads.models.is_open());
        ui.threads.models.apply_catalogs(
            vec![HarnessCatalogResult {
                harness_id: HarnessId::from("test"),
                harness_name: "Test".to_owned(),
                result: harness.list_models(ui.app.working_dir()).await,
            }],
            &mut ui.app,
        );
        assert!(render(&mut ui, 100, 14).contains("Test model low [m]"));
    }

    #[tokio::test]
    async fn long_model_lists_scroll_and_small_terminals_render() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        for index in 0..100 {
            let mut entry = ui.threads.models.models[0].clone();
            entry.model.display_name = format!("Model {index:03}");
            ui.threads.models.models.push(entry);
        }
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        dispatch(&mut ui, key(KeyCode::End), &harness).await;
        assert!(render(&mut ui, 100, 12).contains("› Model 099"));
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&mut ui, size.0, size.1);
        }
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&mut ui, size.0, size.1);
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
                Some(Stage::Models { selected: Some(1) })
            ));
            dispatch(&mut ui, key(KeyCode::Down), &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: Some(0) })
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
                Some(Stage::Models { selected: Some(0) })
            ));
        }
        dispatch(&mut ui, key(KeyCode::Char('9')), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(0) })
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
            let model = &mut ui.threads.models.models[1].model;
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
            let mut entry = ui.threads.models.models[0].clone();
            entry.model.id = format!("model-{index}");
            ui.threads.models.models.push(entry);
        }
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        render(&mut ui, 100, 8);
        for down in [key(KeyCode::PageDown), control_key('f')] {
            dispatch(&mut ui, key(KeyCode::Home), &harness).await;
            dispatch(&mut ui, down, &harness).await;
            assert!(matches!(
                ui.threads.models.stage,
                Some(Stage::Models { selected: Some(6) })
            ));
        }
        dispatch(&mut ui, key(KeyCode::End), &harness).await;
        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(21) })
        ));
        dispatch(&mut ui, control_key('b'), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(15) })
        ));
        dispatch(&mut ui, key(KeyCode::Home), &harness).await;
        dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(0) })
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
        let harness = TestHarness::with_identity("codex", "Codex");
        let mut ui = ui_with_models(&harness).await;
        for entry in &mut ui.threads.models.models {
            entry.harness_id = HarnessId::from("codex");
            entry.harness_name = "Codex".to_owned();
        }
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
                assert!(render(&mut ui, 100, 14).contains("› Other model"));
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
        assert!(render(&mut ui, 100, 14).contains("/codex other"));
    }

    #[tokio::test]
    async fn effort_search_matches_names_and_ignores_descriptions_and_harness() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        ui.threads.models.models[1].model.reasoning_efforts[0].description =
            "High quality reasoning".to_owned();
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('2')), &harness).await;
        for (query, expected) in [
            ("HIGH", vec![1]),
            ("hg", vec![1]),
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
        assert!(render(&mut ui, 100, 14).contains("High quality reasoning"));
    }

    #[tokio::test]
    async fn fuzzy_model_search_ranks_matches_and_navigates_in_display_order() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        ui.threads.models.models[0].model.display_name = "Other test model".to_owned();
        let mut duplicate = ui.threads.models.models[1].clone();
        duplicate.model.id = "duplicate-model".to_owned();
        ui.threads.models.models.push(duplicate);

        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [0, 1, 2]);
        type_query(&mut ui, "OTHMDL", &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1, 2, 0]);
        dispatch(&mut ui, key(KeyCode::Home), &harness).await;
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Models { selected: Some(2) })
        ));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Efforts { model: 2, .. })
        ));
    }

    #[tokio::test]
    async fn search_selects_the_matching_model_and_effort_and_keeps_model_filter_when_going_back() {
        let harness = TestHarness::default();
        let mut ui = ui_with_models(&harness).await;
        dispatch(&mut ui, key(KeyCode::Char('m')), &harness).await;
        type_query(&mut ui, "OTHER", &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        let text = render(&mut ui, 100, 14);
        assert!(text.contains("› Other model"));
        assert!(text.contains("/OTHER"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert!(matches!(
            ui.threads.models.stage,
            Some(Stage::Efforts { model: 1, .. })
        ));
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&mut ui, 100, 14).contains("/OTHER"));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        type_query(&mut ui, "HIGH", &harness).await;
        assert_eq!(ui.threads.models.visible_indices(), [1]);
        assert!(render(&mut ui, 100, 14).contains("› high    high reasoning"));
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
        assert!(render(&mut ui, 100, 14).contains("No matches"));
        for size in [(0, 0), (1, 1), (12, 4), (24, 8)] {
            render(&mut ui, size.0, size.1);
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
                Some(Stage::Models { selected: Some(1) })
            ));
        }
        dispatch(&mut ui, key(KeyCode::Char('h')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('q')), &harness).await;
        assert_eq!(ui.threads.models.search().query, "modelhq");
        assert!(ui.threads.models.is_open());
    }

    #[test]
    fn apply_catalogs_silently_ignores_not_installed_harnesses() {
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        let mut picker = ModelPickerView::default();
        picker.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(ModelCatalog {
                        models: vec![HarnessModel {
                            id: "gpt-5".to_owned(),
                            display_name: "GPT-5".to_owned(),
                            reasoning_efforts: Vec::new(),
                            default_reasoning_effort: "medium".to_owned(),
                        }],
                        default_settings: ModelSettings {
                            model: Some("gpt-5".to_owned()),
                            reasoning_effort: Some("medium".to_owned()),
                        },
                    }),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Err(HarnessError::NotInstalled.into()),
                },
            ],
            &mut app,
        );

        assert_eq!(picker.models.len(), 1);
        assert!(picker.error.is_none());
        assert!(picker.harness_errors.is_empty());
    }

    #[test]
    fn apply_catalogs_reports_no_harnesses_installed_when_all_are_missing() {
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        let mut picker = ModelPickerView::default();
        picker.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Err(HarnessError::NotInstalled.into()),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Err(HarnessError::NotInstalled.into()),
                },
            ],
            &mut app,
        );

        assert!(picker.models.is_empty());
        assert_eq!(picker.error.as_deref(), Some("No harnesses installed"));
        assert!(picker.harness_errors.is_empty());
    }

    #[tokio::test]
    async fn new_thread_model_selection_persists_across_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let cache_path = directory.path().join("new-thread-model.json");
        let (codex, antigravity, harnesses, mut first) = multi_harness_setup();
        first.app.load_new_thread_model(cache_path.clone()).unwrap();

        // Select Antigravity Gemini 3 Pro -> high effort for new threads.
        dispatch(&mut first, key(KeyCode::Char('m')), &harnesses).await;
        dispatch(&mut first, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut first, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut first, key(KeyCode::Enter), &harnesses).await;
        dispatch(&mut first, key(KeyCode::Enter), &harnesses).await;
        assert!(!first.threads.models.is_open());

        // Start a fresh session, load the cache, and apply catalogs.
        let mut second = Tui::new(
            std::env::temp_dir(),
            vec![
                HarnessDescriptor::new("codex", "Codex"),
                HarnessDescriptor::new("antigravity", "Antigravity"),
            ],
            t2code_app::Config::default(),
        );
        second
            .app
            .load_new_thread_model(cache_path.clone())
            .unwrap();
        second.threads.models.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(codex.model_catalog.clone().unwrap()),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Ok(antigravity.model_catalog.clone().unwrap()),
                },
            ],
            &mut second.app,
        );

        assert_eq!(
            second.app.new_thread_harness_id().map(HarnessId::as_str),
            Some("antigravity")
        );
        assert_eq!(
            *second.app.new_thread_settings(),
            ModelSettings {
                model: Some("gemini-3-pro".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );
        assert!(render(&mut second, 100, 14).contains("Gemini 3 Pro high [m]"));

        // Creating a new thread in the restored session uses the cached harness and model.
        dispatch(&mut second, key(KeyCode::Char('n')), &harnesses).await;
        assert_eq!(second.screen, Screen::Conversation);
        assert!(codex.created_settings.lock().unwrap().is_empty());
        assert_eq!(
            antigravity.created_settings.lock().unwrap().as_slice(),
            &[ModelSettings {
                model: Some("gemini-3-pro".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }]
        );

        // Changing model inside the open thread does not overwrite the cached new-thread model.
        for character in "/model".chars() {
            dispatch(&mut second, key(KeyCode::Char(character)), &harnesses).await;
        }
        dispatch(&mut second, key(KeyCode::Enter), &harnesses).await;
        dispatch(&mut second, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut second, key(KeyCode::Enter), &harnesses).await;
        assert_eq!(
            second.app.focused_model_settings().model.as_deref(),
            Some("gemini-3-flash")
        );

        let mut third = Tui::new(
            std::env::temp_dir(),
            vec![
                HarnessDescriptor::new("codex", "Codex"),
                HarnessDescriptor::new("antigravity", "Antigravity"),
            ],
            t2code_app::Config::default(),
        );
        third.app.load_new_thread_model(cache_path).unwrap();
        assert_eq!(
            third.app.new_thread_harness_id().map(HarnessId::as_str),
            Some("antigravity")
        );
        assert_eq!(
            third.app.new_thread_settings().model.as_deref(),
            Some("gemini-3-pro")
        );
    }

    #[test]
    fn cached_model_reconciles_against_loaded_catalogs() {
        let (codex, antigravity, _, _) = multi_harness_setup();
        let codex_catalog = codex.model_catalog.clone().unwrap();
        let agy_catalog = antigravity.model_catalog.clone().unwrap();

        // Removed model falls back to default without overwriting cache file.
        let directory = tempfile::tempdir().unwrap();
        let cache_path = directory.path().join("new-thread-model.json");
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.load_new_thread_model(cache_path.clone()).unwrap();
        app.save_new_thread_model(
            Some(HarnessId::from("antigravity")),
            ModelSettings {
                model: Some("removed-model".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            },
        )
        .unwrap();
        let saved_before = std::fs::read_to_string(&cache_path).unwrap();
        let mut picker = ModelPickerView::default();
        picker.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(codex_catalog.clone()),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Ok(agy_catalog.clone()),
                },
            ],
            &mut app,
        );
        assert_eq!(
            app.new_thread_harness_id().map(HarnessId::as_str),
            Some("codex")
        );
        assert_eq!(app.new_thread_settings().model.as_deref(), Some("gpt-5"));
        assert_eq!(std::fs::read_to_string(&cache_path).unwrap(), saved_before);

        // Unsupported reasoning effort falls back to the model's default effort.
        app.set_new_thread_harness(Some(HarnessId::from("antigravity")));
        app.set_new_thread_settings(ModelSettings {
            model: Some("gemini-3-pro".to_owned()),
            reasoning_effort: Some("ultra".to_owned()),
        });
        picker.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(codex_catalog.clone()),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Ok(agy_catalog),
                },
            ],
            &mut app,
        );
        assert_eq!(
            app.new_thread_harness_id().map(HarnessId::as_str),
            Some("antigravity")
        );
        assert_eq!(
            *app.new_thread_settings(),
            ModelSettings {
                model: Some("gemini-3-pro".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );

        // Transient catalog failure keeps the cached selection intact.
        app.set_new_thread_harness(Some(HarnessId::from("antigravity")));
        app.set_new_thread_settings(ModelSettings {
            model: Some("gemini-3-pro".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        });
        picker.apply_catalogs(
            vec![
                HarnessCatalogResult {
                    harness_id: HarnessId::from("codex"),
                    harness_name: "Codex".to_owned(),
                    result: Ok(codex_catalog),
                },
                HarnessCatalogResult {
                    harness_id: HarnessId::from("antigravity"),
                    harness_name: "Antigravity".to_owned(),
                    result: Err(anyhow::anyhow!("Authentication required")),
                },
            ],
            &mut app,
        );
        assert_eq!(
            app.new_thread_harness_id().map(HarnessId::as_str),
            Some("antigravity")
        );
        assert_eq!(
            app.new_thread_settings().model.as_deref(),
            Some("gemini-3-pro")
        );
    }

    #[tokio::test]
    async fn failed_model_save_shows_error_toast() {
        let directory = tempfile::tempdir().unwrap();
        let cache_path = directory.path().join("new-thread-model.json");
        let (_, _, harnesses, mut ui) = multi_harness_setup();
        ui.app.load_new_thread_model(cache_path.clone()).unwrap();
        std::fs::write(&cache_path, "invalid JSON").unwrap();

        dispatch(&mut ui, key(KeyCode::Char('m')), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Down), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harnesses).await;

        let toast = ui.toasts.items().first().expect("error toast is shown");
        assert_eq!(toast.kind, crate::toast::ToastKind::Error);
        assert!(toast.message.contains("Could not save model selection"));
        assert_eq!(
            std::fs::read_to_string(&cache_path).unwrap(),
            "invalid JSON"
        );
    }

    #[test]
    fn picker_bindings_resolve_to_their_intents() {
        let listing = PickerContext {
            searching: false,
            ready: true,
            failed: false,
        };
        let searching = PickerContext {
            searching: true,
            ..listing
        };
        let loading = PickerContext {
            ready: false,
            ..listing
        };
        let failed = PickerContext {
            failed: true,
            ..listing
        };
        let resolve =
            |key: KeyEvent, context: &PickerContext| keys::resolve(PICKER_BINDINGS, key, context);
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

        for (key, context, expected) in [
            (press(KeyCode::Esc), listing, Some(PickerIntent::Cancel)),
            (
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                listing,
                Some(PickerIntent::Cancel),
            ),
            (
                press(KeyCode::Up),
                listing,
                Some(PickerIntent::Navigate(KeyCode::Up)),
            ),
            (
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
                listing,
                Some(PickerIntent::Navigate(KeyCode::Up)),
            ),
            (
                KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
                listing,
                Some(PickerIntent::Navigate(KeyCode::Up)),
            ),
            (
                press(KeyCode::Char('k')),
                listing,
                Some(PickerIntent::Navigate(KeyCode::Up)),
            ),
            (
                press(KeyCode::Down),
                listing,
                Some(PickerIntent::Navigate(KeyCode::Down)),
            ),
            (
                KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
                listing,
                Some(PickerIntent::Navigate(KeyCode::PageUp)),
            ),
            (
                KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
                listing,
                Some(PickerIntent::Navigate(KeyCode::PageDown)),
            ),
            (
                press(KeyCode::Home),
                listing,
                Some(PickerIntent::Navigate(KeyCode::Home)),
            ),
            (
                press(KeyCode::End),
                listing,
                Some(PickerIntent::Navigate(KeyCode::End)),
            ),
            (press(KeyCode::Left), listing, Some(PickerIntent::Back)),
            (press(KeyCode::Char('h')), listing, Some(PickerIntent::Back)),
            (
                press(KeyCode::Char('/')),
                listing,
                Some(PickerIntent::Search),
            ),
            (press(KeyCode::Enter), listing, Some(PickerIntent::Accept)),
            (press(KeyCode::Enter), loading, None),
            (
                press(KeyCode::Char('1')),
                listing,
                Some(PickerIntent::PickDigit(0)),
            ),
            (
                press(KeyCode::Char('9')),
                listing,
                Some(PickerIntent::PickDigit(8)),
            ),
            (press(KeyCode::Char('r')), listing, None),
            (
                press(KeyCode::Char('r')),
                failed,
                Some(PickerIntent::Refresh),
            ),
            // While the search field is open it types instead.
            (
                press(KeyCode::Char('k')),
                searching,
                Some(PickerIntent::SearchPush),
            ),
            (
                press(KeyCode::Char('/')),
                searching,
                Some(PickerIntent::SearchPush),
            ),
            (
                press(KeyCode::Char('1')),
                searching,
                Some(PickerIntent::SearchPush),
            ),
            (
                press(KeyCode::Backspace),
                searching,
                Some(PickerIntent::SearchPop),
            ),
            (press(KeyCode::Enter), searching, Some(PickerIntent::Accept)),
            (press(KeyCode::Left), searching, None),
            // Nothing else is the picker's.
            (press(KeyCode::Char('x')), listing, None),
        ] {
            assert_eq!(resolve(key, &context), expected, "{key:?} in {context:?}");
        }
    }

    #[test]
    fn the_picker_repeats_its_navigation_and_its_search_field_only() {
        let listing = PickerContext {
            searching: false,
            ready: true,
            failed: false,
        };
        let searching = PickerContext {
            searching: true,
            ..listing
        };
        let repeat = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        let resolve =
            |key: KeyEvent, context: &PickerContext| keys::resolve(PICKER_BINDINGS, key, context);

        for code in [KeyCode::Up, KeyCode::Down, KeyCode::PageUp, KeyCode::End] {
            assert!(
                matches!(
                    resolve(repeat(code), &listing),
                    Some(PickerIntent::Navigate(_))
                ),
                "{code:?}"
            );
        }
        assert_eq!(
            resolve(repeat(KeyCode::Char('x')), &searching),
            Some(PickerIntent::SearchPush)
        );
        // Accepting, cancelling and the numbers wait for a press.
        assert_eq!(resolve(repeat(KeyCode::Enter), &listing), None);
        assert_eq!(resolve(repeat(KeyCode::Esc), &listing), None);
        assert_eq!(resolve(repeat(KeyCode::Char('1')), &listing), None);
    }
}
