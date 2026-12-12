use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use t2code_harness::{
    ElicitationAction, ElicitationField, ElicitationFieldKind, ElicitationForm, ElicitationMode,
    ElicitationRequest, ElicitationStringFormat, ElicitationValue,
};

use crate::wrapping::{ellipsis_line, wrap_with_indent};

pub(super) const ELICITATION_MARKER_COLOR: Color = Color::Blue;

pub(super) enum ElicitationCommand {
    Respond(ElicitationAction),
    OpenUrl(String),
}

pub(super) struct ElicitationState {
    request_id: String,
    mode: ElicitationModeState,
}

enum ElicitationModeState {
    Form(FormState),
    Url(UrlState),
}

struct FormState {
    focused_field: usize,
    fields: Vec<FieldState>,
    error: Option<String>,
}

enum FieldState {
    Text {
        value: String,
        cursor: usize,
    },
    SingleSelect {
        cursor: usize,
        selected: Option<usize>,
    },
    MultiSelect {
        cursor: usize,
        selected: Vec<bool>,
    },
    Boolean {
        value: bool,
    },
}

struct UrlState {
    opened: bool,
    open_error: Option<String>,
}

impl ElicitationState {
    pub(super) fn for_request(request: &ElicitationRequest) -> Self {
        let mode = match &request.mode {
            ElicitationMode::Form(form) => ElicitationModeState::Form(FormState::new(form)),
            ElicitationMode::Url(_) => ElicitationModeState::Url(UrlState {
                opened: false,
                open_error: None,
            }),
        };
        Self {
            request_id: request.id.clone(),
            mode,
        }
    }

    pub(super) fn matches(&self, request: &ElicitationRequest) -> bool {
        self.request_id == request.id
    }

    pub(super) fn mark_url_opened(&mut self, result: std::result::Result<(), String>) {
        if let ElicitationModeState::Url(state) = &mut self.mode {
            match result {
                Ok(()) => {
                    state.opened = true;
                    state.open_error = None;
                }
                Err(error) => {
                    state.open_error = Some(error);
                }
            }
        }
    }

    pub(super) fn handle_paste(&mut self, request: &ElicitationRequest, text: &str) {
        let ElicitationMode::Form(form) = &request.mode else {
            return;
        };
        let ElicitationModeState::Form(state) = &mut self.mode else {
            return;
        };
        if let Some(FieldState::Text { value, cursor }) = state.fields.get_mut(state.focused_field)
        {
            let sanitized = text.replace(['\r', '\n'], " ");
            let byte_index = char_to_byte_index(value, *cursor);
            value.insert_str(byte_index, &sanitized);
            *cursor += sanitized.chars().count();
            state.error = None;
        }
        let _ = form;
    }

    pub(super) fn handle_key(
        &mut self,
        request: &ElicitationRequest,
        key: KeyEvent,
    ) -> Option<ElicitationCommand> {
        if key.code == KeyCode::Esc {
            return Some(ElicitationCommand::Respond(ElicitationAction::Cancel));
        }

        match (&request.mode, &mut self.mode) {
            (ElicitationMode::Url(url), ElicitationModeState::Url(_)) => match key.code {
                KeyCode::Char('o' | 'O') if key.modifiers.is_empty() => {
                    Some(ElicitationCommand::OpenUrl(url.url.clone()))
                }
                KeyCode::Char('y' | 'Y') if key.modifiers.is_empty() => Some(
                    ElicitationCommand::Respond(ElicitationAction::Accept(BTreeMap::new())),
                ),
                KeyCode::Enter => Some(ElicitationCommand::Respond(ElicitationAction::Accept(
                    BTreeMap::new(),
                ))),
                KeyCode::Char('n' | 'N') if key.modifiers.is_empty() => {
                    Some(ElicitationCommand::Respond(ElicitationAction::Decline))
                }
                _ => None,
            },
            (ElicitationMode::Form(form), ElicitationModeState::Form(state)) => {
                state.handle_key(form, key)
            }
            _ => None,
        }
    }
}

impl FormState {
    fn new(form: &ElicitationForm) -> Self {
        let fields = form.fields.iter().map(FieldState::new).collect();
        Self {
            focused_field: 0,
            fields,
            error: None,
        }
    }

    fn handle_key(&mut self, form: &ElicitationForm, key: KeyEvent) -> Option<ElicitationCommand> {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('d' | 'D') => {
                    return Some(ElicitationCommand::Respond(ElicitationAction::Decline));
                }
                KeyCode::Char('s' | 'S') | KeyCode::Enter => {
                    return self.try_submit(form);
                }
                _ => return None,
            }
        }

        if form.fields.is_empty() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => Some(ElicitationCommand::Respond(
                    ElicitationAction::Accept(BTreeMap::new()),
                )),
                KeyCode::Char('n' | 'N') => {
                    Some(ElicitationCommand::Respond(ElicitationAction::Decline))
                }
                _ => None,
            };
        }

        match key.code {
            KeyCode::Tab => {
                self.focused_field = (self.focused_field + 1) % form.fields.len();
                self.error = None;
                return None;
            }
            KeyCode::BackTab => {
                self.focused_field = self
                    .focused_field
                    .checked_sub(1)
                    .unwrap_or(form.fields.len() - 1);
                self.error = None;
                return None;
            }
            _ => {}
        }

        let field_index = self.focused_field;
        let is_last_field = field_index + 1 >= form.fields.len();
        let field_count = form.fields.len();
        let field_schema = &form.fields[field_index];
        let field_state = &mut self.fields[field_index];

        let numbered_option = match key {
            KeyEvent {
                code: KeyCode::Char(digit @ '1'..='9'),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                ..
            } => Some((digit as u8 - b'1') as usize),
            _ => None,
        };

        match field_state {
            FieldState::SingleSelect { cursor, selected } => {
                let option_count = match &field_schema.kind {
                    ElicitationFieldKind::SingleSelect { options, .. } => options.len(),
                    _ => 0,
                };
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => {
                        if option_count > 0 {
                            *cursor = cursor.checked_sub(1).unwrap_or(option_count - 1);
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
                        if option_count > 0 {
                            *cursor = (*cursor + 1) % option_count;
                        }
                    }
                    KeyCode::Char(' ') => {
                        if option_count > 0 {
                            *selected = Some(*cursor);
                            self.error = None;
                        }
                    }
                    KeyCode::Enter | KeyCode::Char('1'..='9') => {
                        if key.code != KeyCode::Enter {
                            *cursor = numbered_option.filter(|&index| index < option_count)?;
                        }
                        if option_count > 0 {
                            *selected = Some(*cursor);
                            self.error = None;
                        }
                        if is_last_field {
                            return self.try_submit(form);
                        }
                        self.focused_field += 1;
                    }
                    KeyCode::Char('d' | 'D') if key.modifiers.is_empty() => {
                        return Some(ElicitationCommand::Respond(ElicitationAction::Decline));
                    }
                    _ => {}
                }
            }
            FieldState::MultiSelect { cursor, selected } => {
                let option_count = selected.len();
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => {
                        if option_count > 0 {
                            *cursor = cursor.checked_sub(1).unwrap_or(option_count - 1);
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
                        if option_count > 0 {
                            *cursor = (*cursor + 1) % option_count;
                        }
                    }
                    KeyCode::Char(' ' | '1'..='9') => {
                        if key.code != KeyCode::Char(' ') {
                            *cursor = numbered_option.filter(|&index| index < option_count)?;
                        }
                        if let Some(slot) = selected.get_mut(*cursor) {
                            *slot = !*slot;
                            self.error = None;
                        }
                    }
                    KeyCode::Enter => {
                        if is_last_field {
                            return self.try_submit(form);
                        }
                        self.focused_field += 1;
                    }
                    KeyCode::Char('d' | 'D') if key.modifiers.is_empty() => {
                        return Some(ElicitationCommand::Respond(ElicitationAction::Decline));
                    }
                    _ => {}
                }
            }
            FieldState::Boolean { value } => match key.code {
                KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right => {
                    *value = !*value;
                    self.error = None;
                }
                KeyCode::Char('y' | 'Y') if key.modifiers.is_empty() => {
                    *value = true;
                    self.error = None;
                }
                KeyCode::Char('n' | 'N') if key.modifiers.is_empty() => {
                    *value = false;
                    self.error = None;
                }
                KeyCode::Up if field_count > 1 => {
                    self.focused_field =
                        self.focused_field.checked_sub(1).unwrap_or(field_count - 1);
                }
                KeyCode::Down if field_count > 1 => {
                    self.focused_field = (self.focused_field + 1) % field_count;
                }
                KeyCode::Enter => {
                    if is_last_field {
                        return self.try_submit(form);
                    }
                    self.focused_field += 1;
                }
                KeyCode::Char('d' | 'D') if key.modifiers.is_empty() => {
                    return Some(ElicitationCommand::Respond(ElicitationAction::Decline));
                }
                _ => {}
            },
            FieldState::Text { value, cursor } => match key.code {
                KeyCode::Up if field_count > 1 => {
                    self.focused_field =
                        self.focused_field.checked_sub(1).unwrap_or(field_count - 1);
                }
                KeyCode::Down if field_count > 1 => {
                    self.focused_field = (self.focused_field + 1) % field_count;
                }
                KeyCode::Left => {
                    *cursor = cursor.saturating_sub(1);
                }
                KeyCode::Right => {
                    *cursor = (*cursor + 1).min(value.chars().count());
                }
                KeyCode::Home => {
                    *cursor = 0;
                }
                KeyCode::End => {
                    *cursor = value.chars().count();
                }
                KeyCode::Backspace => {
                    if *cursor > 0 {
                        let remove_at = *cursor - 1;
                        let start = char_to_byte_index(value, remove_at);
                        let end = char_to_byte_index(value, *cursor);
                        value.replace_range(start..end, "");
                        *cursor = remove_at;
                        self.error = None;
                    }
                }
                KeyCode::Delete => {
                    let len = value.chars().count();
                    if *cursor < len {
                        let start = char_to_byte_index(value, *cursor);
                        let end = char_to_byte_index(value, *cursor + 1);
                        value.replace_range(start..end, "");
                        self.error = None;
                    }
                }
                KeyCode::Enter => {
                    if is_last_field {
                        return self.try_submit(form);
                    }
                    self.focused_field += 1;
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    let byte_index = char_to_byte_index(value, *cursor);
                    value.insert(byte_index, c);
                    *cursor += 1;
                    self.error = None;
                }
                _ => {}
            },
        }
        None
    }

    fn try_submit(&mut self, form: &ElicitationForm) -> Option<ElicitationCommand> {
        let mut values = BTreeMap::new();
        for (index, (field, state)) in form.fields.iter().zip(&self.fields).enumerate() {
            match validate_field(field, state) {
                Ok(Some(value)) => {
                    values.insert(field.name.clone(), value);
                }
                Ok(None) => {}
                Err(message) => {
                    self.focused_field = index;
                    self.error = Some(message);
                    return None;
                }
            }
        }
        self.error = None;
        Some(ElicitationCommand::Respond(ElicitationAction::Accept(
            values,
        )))
    }
}

impl FieldState {
    fn new(field: &ElicitationField) -> Self {
        match &field.kind {
            ElicitationFieldKind::Text { default, .. } => {
                let value = default.clone().unwrap_or_default();
                let cursor = value.chars().count();
                Self::Text { value, cursor }
            }
            ElicitationFieldKind::Integer { default, .. } => {
                let value = default.map(|n| n.to_string()).unwrap_or_default();
                let cursor = value.chars().count();
                Self::Text { value, cursor }
            }
            ElicitationFieldKind::Number { default, .. } => {
                let value = default.map(|n| n.to_string()).unwrap_or_default();
                let cursor = value.chars().count();
                Self::Text { value, cursor }
            }
            ElicitationFieldKind::SingleSelect { options, default } => {
                let selected = default
                    .as_ref()
                    .and_then(|default| options.iter().position(|opt| &opt.value == default))
                    .or_else(|| (!options.is_empty() && field.required).then_some(0));
                Self::SingleSelect {
                    cursor: selected.unwrap_or(0),
                    selected,
                }
            }
            ElicitationFieldKind::MultiSelect {
                options, default, ..
            } => {
                let selected = options
                    .iter()
                    .map(|opt| default.iter().any(|value| value == &opt.value))
                    .collect();
                Self::MultiSelect {
                    cursor: 0,
                    selected,
                }
            }
            ElicitationFieldKind::Boolean { default } => Self::Boolean {
                value: default.unwrap_or(false),
            },
        }
    }
}

fn validate_field(
    field: &ElicitationField,
    state: &FieldState,
) -> std::result::Result<Option<ElicitationValue>, String> {
    let label = field.label();
    match (&field.kind, state) {
        (
            ElicitationFieldKind::Text {
                min_length,
                max_length,
                format,
                ..
            },
            FieldState::Text { value, .. },
        ) => {
            if value.is_empty() {
                if field.required {
                    return Err(format!("{label} is required"));
                }
                return Ok(None);
            }
            let char_len = value.chars().count() as u32;
            if let Some(min) = min_length
                && char_len < *min
            {
                return Err(format!("{label} must be at least {min} characters"));
            }
            if let Some(max) = max_length
                && char_len > *max
            {
                return Err(format!("{label} must be at most {max} characters"));
            }
            if let Some(format) = format
                && !matches_string_format(value, *format)
            {
                return Err(format!("{label} must be a valid {}", format.label()));
            }
            Ok(Some(ElicitationValue::String(value.clone())))
        }
        (
            ElicitationFieldKind::Integer {
                minimum, maximum, ..
            },
            FieldState::Text { value, .. },
        ) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                if field.required {
                    return Err(format!("{label} is required"));
                }
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<i64>()
                .map_err(|_| format!("{label} must be an integer"))?;
            if let Some(min) = minimum
                && parsed < *min
            {
                return Err(format!("{label} must be at least {min}"));
            }
            if let Some(max) = maximum
                && parsed > *max
            {
                return Err(format!("{label} must be at most {max}"));
            }
            Ok(Some(ElicitationValue::Integer(parsed)))
        }
        (
            ElicitationFieldKind::Number {
                minimum, maximum, ..
            },
            FieldState::Text { value, .. },
        ) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                if field.required {
                    return Err(format!("{label} is required"));
                }
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| format!("{label} must be a number"))?;
            if let Some(min) = minimum
                && parsed < *min
            {
                return Err(format!("{label} must be at least {min}"));
            }
            if let Some(max) = maximum
                && parsed > *max
            {
                return Err(format!("{label} must be at most {max}"));
            }
            Ok(Some(ElicitationValue::Number(parsed)))
        }
        (
            ElicitationFieldKind::SingleSelect { options, .. },
            FieldState::SingleSelect { selected, .. },
        ) => match selected.and_then(|idx| options.get(idx)) {
            Some(option) => Ok(Some(ElicitationValue::String(option.value.clone()))),
            None if field.required => Err(format!("{label} requires a selection")),
            None => Ok(None),
        },
        (
            ElicitationFieldKind::MultiSelect {
                options,
                min_items,
                max_items,
                ..
            },
            FieldState::MultiSelect { selected, .. },
        ) => {
            let chosen = options
                .iter()
                .zip(selected)
                .filter(|(_, checked)| **checked)
                .map(|(opt, _)| opt.value.clone())
                .collect::<Vec<_>>();
            let count = chosen.len() as u64;
            if field.required && chosen.is_empty() && min_items.unwrap_or(1) > 0 {
                return Err(format!("{label} requires at least one selection"));
            }
            if let Some(min) = min_items
                && count < *min
            {
                return Err(format!("{label} requires at least {min} selections"));
            }
            if let Some(max) = max_items
                && count > *max
            {
                return Err(format!("{label} allows at most {max} selections"));
            }
            if chosen.is_empty() && !field.required {
                Ok(None)
            } else {
                Ok(Some(ElicitationValue::StringArray(chosen)))
            }
        }
        (ElicitationFieldKind::Boolean { .. }, FieldState::Boolean { value }) => {
            Ok(Some(ElicitationValue::Boolean(*value)))
        }
        _ => Ok(None),
    }
}

fn matches_string_format(value: &str, format: ElicitationStringFormat) -> bool {
    match format {
        ElicitationStringFormat::Email => {
            let Some((local, domain)) = value.split_once('@') else {
                return false;
            };
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        }
        ElicitationStringFormat::Uri => value.contains("://") && !value.starts_with("://"),
        ElicitationStringFormat::Date => {
            let bytes = value.as_bytes();
            bytes.len() == 10
                && bytes[4] == b'-'
                && bytes[7] == b'-'
                && bytes[..4].iter().all(u8::is_ascii_digit)
                && bytes[5..7].iter().all(u8::is_ascii_digit)
                && bytes[8..10].iter().all(u8::is_ascii_digit)
        }
        ElicitationStringFormat::DateTime => {
            value.len() >= 16 && (value.contains('T') || value.contains(' '))
        }
    }
}

fn char_to_byte_index(s: &str, char_index: usize) -> usize {
    s.char_indices()
        .nth(char_index)
        .map_or(s.len(), |(byte_index, _)| byte_index)
}

pub(super) struct ElicitationPrompt {
    lines: Vec<Line<'static>>,
    focus_line: usize,
    actions: Line<'static>,
}

impl ElicitationPrompt {
    pub(super) fn new(request: &ElicitationRequest, state: &ElicitationState, width: u16) -> Self {
        let text_width = width.saturating_sub(2);
        let mut lines = vec![Line::default()];
        let mut focus_line = 1;

        let actions = match (&request.mode, &state.mode) {
            (ElicitationMode::Url(url), ElicitationModeState::Url(url_state)) => {
                let message = strip_ansi_escapes::strip_str(&request.message);
                let title = if message.trim().is_empty() {
                    "Open URL to continue?".to_owned()
                } else {
                    message
                };
                for line in title.lines() {
                    lines.extend(wrap_with_indent(line, text_width, "", "").into_iter().map(
                        |wrapped| {
                            Line::styled(wrapped, Style::default().add_modifier(Modifier::BOLD))
                        },
                    ));
                }
                lines.push(Line::default());
                let clean_url = strip_ansi_escapes::strip_str(&url.url);
                for wrapped in wrap_with_indent(&clean_url, text_width, "", "") {
                    lines.push(Line::styled(
                        wrapped,
                        Style::default()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::UNDERLINED),
                    ));
                }
                if let Some(error) = &url_state.open_error {
                    lines.push(Line::default());
                    lines.push(Line::styled(
                        format!("Could not open browser: {error}"),
                        Style::default().fg(Color::Red),
                    ));
                } else if url_state.opened {
                    lines.push(Line::default());
                    lines.push(Line::styled(
                        "Opened in browser. Confirm when ready.",
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                lines.push(Line::default());
                action_bar(&[
                    ("open ", "o"),
                    ("confirm ", "y"),
                    ("decline ", "n"),
                    ("cancel ", "esc"),
                ])
            }
            (ElicitationMode::Form(form), ElicitationModeState::Form(form_state)) => {
                let title_text = form
                    .title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or(&request.message);
                let title_clean = strip_ansi_escapes::strip_str(title_text);
                for line in title_clean.lines() {
                    lines.extend(wrap_with_indent(line, text_width, "", "").into_iter().map(
                        |wrapped| {
                            Line::styled(wrapped, Style::default().add_modifier(Modifier::BOLD))
                        },
                    ));
                }

                let subtitle = if form
                    .title
                    .as_deref()
                    .is_some_and(|title| !title.trim().is_empty())
                {
                    let msg = request.message.trim();
                    if !msg.is_empty() && Some(msg) != form.title.as_deref().map(str::trim) {
                        Some(msg)
                    } else {
                        form.description
                            .as_deref()
                            .map(str::trim)
                            .filter(|d| !d.is_empty())
                    }
                } else {
                    form.description
                        .as_deref()
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                };
                if let Some(subtitle) = subtitle {
                    let clean = strip_ansi_escapes::strip_str(subtitle);
                    for line in clean.lines() {
                        lines.extend(wrap_with_indent(line, text_width, "", "").into_iter().map(
                            |wrapped| Line::styled(wrapped, Style::default().fg(Color::Gray)),
                        ));
                    }
                }

                lines.push(Line::default());
                for (index, (field, field_state)) in
                    form.fields.iter().zip(&form_state.fields).enumerate()
                {
                    let focused = index == form_state.focused_field;
                    if focused {
                        focus_line = lines.len();
                    }
                    render_field(&mut lines, field, field_state, focused, text_width);
                    if focused {
                        focus_line = lines.len().saturating_sub(1);
                    }
                }

                if let Some(error) = &form_state.error {
                    lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
                }
                lines.push(Line::default());

                form_action_bar(form, form_state)
            }
            _ => action_bar(&[("cancel ", "esc")]),
        };

        Self {
            lines,
            focus_line,
            actions,
        }
    }

    pub(super) fn height(&self) -> u16 {
        self.lines
            .len()
            .saturating_add(2)
            .min(usize::from(u16::MAX)) as u16
    }

    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        if area.is_empty() {
            return;
        }
        let actions_y = area.bottom().saturating_sub(2).max(area.y);
        let body_area = Rect::new(area.x, area.y, area.width, actions_y - area.y);
        let body_height = usize::from(body_area.height);

        let mut lines = if self.lines.len() > body_height && body_height > 0 {
            let max_scroll = self.lines.len().saturating_sub(body_height);
            let scroll = self
                .focus_line
                .saturating_add(1)
                .saturating_sub(body_height)
                .min(max_scroll);
            let mut slice = self
                .lines
                .iter()
                .skip(scroll)
                .take(body_height)
                .cloned()
                .collect::<Vec<_>>();
            if scroll + body_height < self.lines.len()
                && let Some(last_line) = slice.last_mut()
            {
                *last_line = Line::raw(ellipsis_line(
                    &last_line.to_string(),
                    area.width.saturating_sub(2),
                ));
            }
            slice
        } else {
            self.lines.clone()
        };

        if lines.len() > body_height && body_height > 0 {
            lines.truncate(body_height);
        }

        let marker_style = Style::default().fg(ELICITATION_MARKER_COLOR);
        let action_row = actions_y.saturating_sub(area.y);
        let first_text_row = lines.iter().position(|line| !line.to_string().is_empty());
        let marker_lines = (0..area.height)
            .map(|row| {
                let row_index = usize::from(row);
                let is_between_text_and_actions = first_text_row
                    .is_some_and(|first| (first..=usize::from(action_row)).contains(&row_index));
                if is_between_text_and_actions {
                    Line::from(Span::styled("▎ ", marker_style))
                } else {
                    Line::default()
                }
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(marker_lines),
            Rect::new(area.x, area.y, 2.min(area.width), area.height),
        );

        let text_area = Rect::new(
            body_area.x.saturating_add(2),
            body_area.y,
            body_area.width.saturating_sub(2),
            body_area.height,
        );
        frame.render_widget(Paragraph::new(lines), text_area);

        frame.render_widget(
            Paragraph::new(self.actions.clone()),
            Rect::new(
                area.x.saturating_add(2),
                actions_y,
                area.width.saturating_sub(2),
                1,
            ),
        );
    }
}

fn render_field(
    lines: &mut Vec<Line<'static>>,
    field: &ElicitationField,
    state: &FieldState,
    focused: bool,
    text_width: u16,
) {
    let prefix = if focused { "› " } else { "  " };
    let prefix_style = if focused {
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let label_style = if focused {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let hint = field_hint(&field.kind);

    match (&field.kind, state) {
        (ElicitationFieldKind::Boolean { .. }, FieldState::Boolean { value }) => {
            let mut spans = vec![
                Span::styled(prefix, prefix_style),
                Span::styled(field.label().to_owned(), label_style),
            ];
            if field.required {
                spans.push(Span::styled("*", Style::default().fg(Color::Blue)));
            }
            spans.push(Span::raw("  "));
            let (yes_marker, no_marker) = if *value {
                ("●", "○")
            } else {
                ("○", "●")
            };
            let yes_style = if *value {
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let no_style = if !*value {
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            spans.push(Span::styled(format!("{yes_marker} Yes"), yes_style));
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("{no_marker} No"), no_style));
            lines.push(Line::from(spans));
            push_description(lines, field, focused, text_width);
        }
        (
            ElicitationFieldKind::Text { .. }
            | ElicitationFieldKind::Integer { .. }
            | ElicitationFieldKind::Number { .. },
            FieldState::Text { value, cursor },
        ) => {
            let mut header_spans = vec![
                Span::styled(prefix, prefix_style),
                Span::styled(field.label().to_owned(), label_style),
            ];
            if field.required {
                header_spans.push(Span::styled("*", Style::default().fg(Color::Blue)));
            }
            if let Some(hint) = hint {
                header_spans.push(Span::styled(
                    format!(" ({hint})"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            header_spans.push(Span::raw(": "));
            if focused {
                let byte_index = char_to_byte_index(value, *cursor);
                let before = &value[..byte_index];
                let after = &value[byte_index..];
                if !before.is_empty() {
                    header_spans.push(Span::raw(before.to_owned()));
                }
                if let Some(ch) = after.chars().next() {
                    let rest = &after[ch.len_utf8()..];
                    header_spans.push(Span::styled(
                        ch.to_string(),
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                    if !rest.is_empty() {
                        header_spans.push(Span::raw(rest.to_owned()));
                    }
                } else {
                    header_spans.push(Span::styled(
                        " ",
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                }
            } else if value.is_empty() {
                header_spans.push(Span::styled(
                    "(empty)",
                    Style::default().fg(Color::DarkGray),
                ));
            } else {
                header_spans.push(Span::styled(
                    value.clone(),
                    Style::default().fg(Color::Gray),
                ));
            }
            lines.push(Line::from(header_spans));
            push_description(lines, field, focused, text_width);
        }
        (
            ElicitationFieldKind::SingleSelect { options, .. },
            FieldState::SingleSelect { cursor, selected },
        ) => {
            push_field_header(lines, field, prefix, prefix_style, label_style, hint);
            push_description(lines, field, focused, text_width);
            for (opt_index, option) in options.iter().enumerate() {
                let is_selected = *selected == Some(opt_index);
                let is_cursor = focused && *cursor == opt_index;
                let marker = if is_selected { "●" } else { "○" };
                let pointer = if is_cursor { "› " } else { "  " };
                let style = if is_cursor {
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD)
                } else if is_selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(pointer, prefix_style),
                    Span::styled(format!("{marker} {}", option.title), style),
                ]));
            }
        }
        (
            ElicitationFieldKind::MultiSelect { options, .. },
            FieldState::MultiSelect { cursor, selected },
        ) => {
            push_field_header(lines, field, prefix, prefix_style, label_style, hint);
            push_description(lines, field, focused, text_width);
            for (opt_index, option) in options.iter().enumerate() {
                let checked = selected.get(opt_index).copied().unwrap_or(false);
                let is_cursor = focused && *cursor == opt_index;
                let marker = if checked { "[x]" } else { "[ ]" };
                let pointer = if is_cursor { "› " } else { "  " };
                let style = if is_cursor {
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD)
                } else if checked {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(pointer, prefix_style),
                    Span::styled(format!("{marker} {}", option.title), style),
                ]));
            }
        }
        _ => {}
    }
}

fn push_field_header(
    lines: &mut Vec<Line<'static>>,
    field: &ElicitationField,
    prefix: &'static str,
    prefix_style: Style,
    label_style: Style,
    hint: Option<String>,
) {
    let mut spans = vec![
        Span::styled(prefix, prefix_style),
        Span::styled(field.label().to_owned(), label_style),
    ];
    if field.required {
        spans.push(Span::styled("*", Style::default().fg(Color::Blue)));
    }
    if let Some(hint) = hint {
        spans.push(Span::styled(
            format!(" ({hint})"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(spans));
}

fn push_description(
    lines: &mut Vec<Line<'static>>,
    field: &ElicitationField,
    focused: bool,
    text_width: u16,
) {
    if !focused {
        return;
    }
    let Some(description) = field
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    else {
        return;
    };
    let clean = strip_ansi_escapes::strip_str(description);
    for wrapped in wrap_with_indent(&clean, text_width.saturating_sub(2), "  ", "  ") {
        lines.push(Line::styled(wrapped, Style::default().fg(Color::DarkGray)));
    }
}

fn field_hint(kind: &ElicitationFieldKind) -> Option<String> {
    match kind {
        ElicitationFieldKind::Text { format, .. } => format.map(|f| f.label().to_owned()),
        ElicitationFieldKind::Integer {
            minimum, maximum, ..
        } => match (minimum, maximum) {
            (Some(min), Some(max)) => Some(format!("{min}..{max}")),
            (Some(min), None) => Some(format!(">={min}")),
            (None, Some(max)) => Some(format!("<={max}")),
            (None, None) => Some("integer".to_owned()),
        },
        ElicitationFieldKind::Number {
            minimum, maximum, ..
        } => match (minimum, maximum) {
            (Some(min), Some(max)) => Some(format!("{min}..{max}")),
            (Some(min), None) => Some(format!(">={min}")),
            (None, Some(max)) => Some(format!("<={max}")),
            (None, None) => Some("number".to_owned()),
        },
        ElicitationFieldKind::MultiSelect {
            min_items,
            max_items,
            ..
        } => match (min_items, max_items) {
            (Some(min), Some(max)) => Some(format!("choose {min}..{max}")),
            (Some(min), None) => Some(format!("choose >={min}")),
            (None, Some(max)) => Some(format!("choose <={max}")),
            (None, None) => None,
        },
        ElicitationFieldKind::SingleSelect { .. } | ElicitationFieldKind::Boolean { .. } => None,
    }
}

fn form_action_bar(form: &ElicitationForm, state: &FormState) -> Line<'static> {
    if form.fields.is_empty() {
        return action_bar(&[("confirm ", "y"), ("decline ", "n"), ("cancel ", "esc")]);
    }
    let focused_kind = &form.fields[state.focused_field].kind;
    let multi_field = form.fields.len() > 1;
    let is_last = state.focused_field + 1 >= form.fields.len();
    let enter_label = if is_last { "submit " } else { "next " };

    let mut items: Vec<(&'static str, &'static str)> = Vec::new();
    match focused_kind {
        ElicitationFieldKind::SingleSelect { .. } => {
            items.push(("move ", "↑↓"));
            items.push(("select ", "space"));
        }
        ElicitationFieldKind::MultiSelect { .. } => {
            items.push(("move ", "↑↓"));
            items.push(("toggle ", "space"));
        }
        ElicitationFieldKind::Boolean { .. } => {
            items.push(("toggle ", "space"));
        }
        ElicitationFieldKind::Text { .. }
        | ElicitationFieldKind::Integer { .. }
        | ElicitationFieldKind::Number { .. } => {}
    }
    if multi_field {
        items.push(("field ", "tab"));
    }
    items.push((enter_label, "enter"));
    items.push(("decline ", "ctrl+d"));
    items.push(("cancel ", "esc"));
    action_bar(&items)
}

fn action_bar(items: &[(&str, &str)]) -> Line<'static> {
    let action_style = Style::default().fg(Color::Gray);
    let key_style = action_style.add_modifier(Modifier::BOLD);
    let sep_style = Style::default().fg(Color::DarkGray);
    let mut spans = Vec::with_capacity(items.len() * 3);
    for (index, (label, key)) in items.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", sep_style));
        }
        spans.push(Span::styled((*label).to_owned(), action_style));
        spans.push(Span::styled((*key).to_owned(), key_style));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_harness::{
        ElicitationAction, ElicitationField, ElicitationFieldKind, ElicitationForm,
        ElicitationMode, ElicitationOption, ElicitationRequest, ElicitationStringFormat,
        ElicitationUrl, ElicitationValue,
    };

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn sample_form_request() -> ElicitationRequest {
        ElicitationRequest {
            id: "q-1".to_owned(),
            message: "Choose how to configure the deployment".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                title: Some("Deploy settings".to_owned()),
                description: None,
                fields: vec![
                    ElicitationField {
                        name: "env".to_owned(),
                        title: Some("Environment".to_owned()),
                        description: Some("Target cluster".to_owned()),
                        required: true,
                        kind: ElicitationFieldKind::SingleSelect {
                            options: vec![
                                ElicitationOption {
                                    value: "staging".to_owned(),
                                    title: "Staging".to_owned(),
                                },
                                ElicitationOption {
                                    value: "prod".to_owned(),
                                    title: "Production".to_owned(),
                                },
                            ],
                            default: Some("staging".to_owned()),
                        },
                    },
                    ElicitationField {
                        name: "regions".to_owned(),
                        title: Some("Regions".to_owned()),
                        description: None,
                        required: true,
                        kind: ElicitationFieldKind::MultiSelect {
                            options: vec![
                                ElicitationOption {
                                    value: "us".to_owned(),
                                    title: "US East".to_owned(),
                                },
                                ElicitationOption {
                                    value: "eu".to_owned(),
                                    title: "EU West".to_owned(),
                                },
                            ],
                            default: vec!["us".to_owned()],
                            min_items: Some(1),
                            max_items: Some(2),
                        },
                    },
                    ElicitationField {
                        name: "replicas".to_owned(),
                        title: Some("Replicas".to_owned()),
                        description: None,
                        required: true,
                        kind: ElicitationFieldKind::Integer {
                            default: Some(2),
                            minimum: Some(1),
                            maximum: Some(10),
                        },
                    },
                    ElicitationField {
                        name: "dry_run".to_owned(),
                        title: Some("Dry run".to_owned()),
                        description: None,
                        required: false,
                        kind: ElicitationFieldKind::Boolean {
                            default: Some(true),
                        },
                    },
                ],
            }),
        }
    }

    #[test]
    fn fills_multi_field_form_and_submits_typed_values() {
        let request = sample_form_request();
        let mut state = ElicitationState::for_request(&request);

        // Field 0 (SingleSelect): move down to Production and press Enter -> selects & moves to field 1
        assert!(state.handle_key(&request, key(KeyCode::Down)).is_none());
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());

        // Field 1 (MultiSelect): US is checked by default; move down to EU, Space to check, Enter to advance
        assert!(state.handle_key(&request, key(KeyCode::Down)).is_none());
        assert!(
            state
                .handle_key(&request, key(KeyCode::Char(' ')))
                .is_none()
        );
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());

        // Field 2 (Integer): default is "2"; backspace and type "5", Enter to advance
        assert!(
            state
                .handle_key(&request, key(KeyCode::Backspace))
                .is_none()
        );
        assert!(
            state
                .handle_key(&request, key(KeyCode::Char('5')))
                .is_none()
        );
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());

        // Field 3 (Boolean): default is true; press 'n' for false, Enter to submit
        assert!(
            state
                .handle_key(&request, key(KeyCode::Char('n')))
                .is_none()
        );
        let command = state
            .handle_key(&request, key(KeyCode::Enter))
            .expect("last field Enter submits");

        let ElicitationCommand::Respond(ElicitationAction::Accept(values)) = command else {
            panic!("expected Accept response");
        };
        assert_eq!(
            values.get("env"),
            Some(&ElicitationValue::String("prod".to_owned()))
        );
        assert_eq!(
            values.get("regions"),
            Some(&ElicitationValue::StringArray(vec![
                "us".to_owned(),
                "eu".to_owned()
            ]))
        );
        assert_eq!(values.get("replicas"), Some(&ElicitationValue::Integer(5)));
        assert_eq!(
            values.get("dry_run"),
            Some(&ElicitationValue::Boolean(false))
        );
    }

    #[test]
    fn number_keys_choose_single_options_and_toggle_multiple_options() {
        let request = sample_form_request();
        let mut state = ElicitationState::for_request(&request);

        for code in ['9', '2', '2'] {
            assert!(
                state
                    .handle_key(&request, key(KeyCode::Char(code)))
                    .is_none()
            );
        }
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
        let Some(ElicitationCommand::Respond(ElicitationAction::Accept(values))) =
            state.handle_key(&request, key(KeyCode::Enter))
        else {
            panic!("expected a submitted form");
        };
        assert_eq!(
            values.get("env"),
            Some(&ElicitationValue::String("prod".into()))
        );
        assert_eq!(
            values.get("regions"),
            Some(&ElicitationValue::StringArray(vec![
                "us".into(),
                "eu".into()
            ]))
        );
    }

    #[test]
    fn validates_constraints_before_submitting() {
        let request = ElicitationRequest {
            id: "q-2".to_owned(),
            message: "Contact".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                title: None,
                description: None,
                fields: vec![ElicitationField {
                    name: "email".to_owned(),
                    title: Some("Email".to_owned()),
                    description: None,
                    required: true,
                    kind: ElicitationFieldKind::Text {
                        default: None,
                        min_length: Some(5),
                        max_length: None,
                        pattern: None,
                        format: Some(ElicitationStringFormat::Email),
                    },
                }],
            }),
        };
        let mut state = ElicitationState::for_request(&request);

        // Empty required field -> rejected
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
        let prompt = ElicitationPrompt::new(&request, &state, 60);
        assert!(
            prompt
                .lines
                .iter()
                .any(|line| line.to_string().contains("Email is required"))
        );

        // Invalid email -> rejected
        state.handle_paste(&request, "not-an-email");
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
        let prompt = ElicitationPrompt::new(&request, &state, 60);
        assert!(
            prompt
                .lines
                .iter()
                .any(|line| line.to_string().contains("valid email"))
        );

        // Ctrl+D declines even when invalid
        assert!(matches!(
            state.handle_key(&request, ctrl(KeyCode::Char('d'))),
            Some(ElicitationCommand::Respond(ElicitationAction::Decline))
        ));
    }

    #[test]
    fn handles_url_elicitation_actions_and_renders_cleanly() {
        let request = ElicitationRequest {
            id: "q-url".to_owned(),
            message: "Sign in to GitHub to continue".to_owned(),
            mode: ElicitationMode::Url(ElicitationUrl {
                elicitation_id: "elicit-1".to_owned(),
                url: "https://github.com/login/device".to_owned(),
            }),
        };
        let mut state = ElicitationState::for_request(&request);

        assert!(matches!(
            state.handle_key(&request, key(KeyCode::Char('o'))),
            Some(ElicitationCommand::OpenUrl(url)) if url == "https://github.com/login/device"
        ));
        state.mark_url_opened(Ok(()));

        let prompt = ElicitationPrompt::new(&request, &state, 60);
        let height = prompt.height();
        let mut terminal = Terminal::new(TestBackend::new(60, height)).unwrap();
        terminal
            .draw(|frame| prompt.draw(frame, frame.area()))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .chunks(60)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("▎ Sign in to GitHub to continue"));
        assert!(rendered.contains("▎ https://github.com/login/device"));
        assert!(rendered.contains("open o"));
        assert!(rendered.contains("confirm y"));

        assert!(matches!(
            state.handle_key(&request, key(KeyCode::Char('y'))),
            Some(ElicitationCommand::Respond(ElicitationAction::Accept(_)))
        ));
        assert!(matches!(
            state.handle_key(&request, key(KeyCode::Char('n'))),
            Some(ElicitationCommand::Respond(ElicitationAction::Decline))
        ));
        assert!(matches!(
            state.handle_key(&request, key(KeyCode::Esc)),
            Some(ElicitationCommand::Respond(ElicitationAction::Cancel))
        ));
    }
}
