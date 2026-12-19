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
    confirmed: Vec<bool>,
    skipped: Vec<bool>,
    focused_question: usize,
    questions: Vec<usize>,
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
        let input = state.input_field(form);
        if let Some(&field) = state.questions.get(state.focused_question)
            && input != field
            && let FieldState::SingleSelect { cursor, selected } = &mut state.fields[field]
        {
            *selected = Some(*cursor);
        }
        if let Some(FieldState::Text { value, cursor }) = state.fields.get_mut(input) {
            let sanitized = text.replace(['\r', '\n'], " ");
            let byte_index = char_to_byte_index(value, *cursor);
            value.insert_str(byte_index, &sanitized);
            *cursor += sanitized.chars().count();
            state.error = None;
            let question = state.questions[state.focused_question];
            state.skipped[question] = false;
            state.confirmed[question] = false;
        }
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
        Self {
            confirmed: vec![false; form.fields.len()],
            skipped: vec![false; form.fields.len()],
            focused_question: 0,
            questions: form
                .fields
                .iter()
                .enumerate()
                .filter(|(_, field)| {
                    !form
                        .custom_answers
                        .values()
                        .any(|custom| custom.field_name == field.name)
                })
                .map(|(index, _)| index)
                .collect(),
            fields: form.fields.iter().map(FieldState::new).collect(),
            error: None,
        }
    }

    fn custom_field(form: &ElicitationForm, field: usize) -> Option<usize> {
        let custom = form.custom_answers.get(&form.fields[field].name)?;
        form.fields
            .iter()
            .position(|field| field.name == custom.field_name)
    }

    fn custom_option(form: &ElicitationForm, field: usize) -> Option<&str> {
        form.custom_answers
            .get(&form.fields[field].name)
            .map(|custom| custom.option_value.as_str())
    }

    fn input_field(&self, form: &ElicitationForm) -> usize {
        let Some(&field) = self.questions.get(self.focused_question) else {
            return self.fields.len();
        };
        if let (
            ElicitationFieldKind::SingleSelect { options, .. },
            FieldState::SingleSelect { cursor, .. },
        ) = (&form.fields[field].kind, &self.fields[field])
            && let Some(option) = options.get(*cursor)
            && Some(option.value.as_str()) == Self::custom_option(form, field)
            && let Some(note) = Self::custom_field(form, field)
        {
            return note;
        }
        field
    }

    fn handle_key(&mut self, form: &ElicitationForm, key: KeyEvent) -> Option<ElicitationCommand> {
        if key.code == KeyCode::Enter && key.kind != KeyEventKind::Press {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('d' | 'D') => {
                    Some(ElicitationCommand::Respond(ElicitationAction::Decline))
                }
                KeyCode::Char('s' | 'S') | KeyCode::Enter => self.try_submit(form),
                _ => None,
            };
        }
        if self.questions.is_empty() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => self.try_submit(form),
                KeyCode::Char('n' | 'N') => {
                    Some(ElicitationCommand::Respond(ElicitationAction::Decline))
                }
                _ => None,
            };
        }

        let count = self.questions.len();
        let navigation = match key.code {
            KeyCode::Left if count > 1 => Some((self.focused_question + count - 1) % count),
            KeyCode::Right if count > 1 => Some((self.focused_question + 1) % count),
            KeyCode::BackTab => Some((self.focused_question + count - 1) % count),
            KeyCode::Tab => Some((self.focused_question + 1) % count),
            _ => None,
        };
        if let Some(index) = navigation {
            let current = self.questions[self.focused_question];
            if index != self.focused_question && !self.confirmed[current] {
                self.skipped[current] = true;
            }
            self.focused_question = index;
            self.error = None;
            return None;
        }

        let field = self.questions[self.focused_question];
        let input = self.input_field(form);
        if input != field && !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            if let FieldState::SingleSelect { cursor, selected } = &mut self.fields[field] {
                *selected = Some(*cursor);
            }
            self.skipped[field] = false;
            if key.code == KeyCode::Enter {
                return self.try_submit(form);
            }
            edit_text(&mut self.fields[input], key);
            self.confirmed[field] = false;
            self.error = None;
            return None;
        }
        if key.code == KeyCode::Enter && self.skipped[field] {
            return self.try_submit(form);
        }

        let numbered_option = match key {
            KeyEvent {
                code: KeyCode::Char(digit @ '1'..='9'),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                ..
            } => Some((digit as u8 - b'1') as usize),
            _ => None,
        };

        match (&form.fields[field].kind, &mut self.fields[field]) {
            (
                ElicitationFieldKind::SingleSelect { options, .. },
                FieldState::SingleSelect { cursor, selected },
            ) => match key.code {
                KeyCode::Enter if options.is_empty() => return self.try_submit(form),
                KeyCode::Enter | KeyCode::Char(' ' | '1'..='9') => {
                    let index = if matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
                        *cursor
                    } else {
                        numbered_option?
                    };
                    options.get(index)?;
                    *cursor = index;
                    *selected = Some(index);
                    self.skipped[field] = false;
                    self.confirmed[field] = false;
                    self.error = None;
                    if key.code == KeyCode::Enter {
                        return self.try_submit(form);
                    }
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') if !options.is_empty() => {
                    *cursor = move_option(*cursor, options.len(), key.code);
                    *selected = Some(*cursor);
                    self.skipped[field] = false;
                    self.confirmed[field] = false;
                    self.error = None;
                }
                _ => {}
            },
            (_, FieldState::MultiSelect { cursor, selected }) => match key.code {
                KeyCode::Enter => return self.try_submit(form),
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') if !selected.is_empty() => {
                    *cursor = move_option(*cursor, selected.len(), key.code);
                }
                KeyCode::Char(' ' | '1'..='9') => {
                    let index = if key.code == KeyCode::Char(' ') {
                        *cursor
                    } else {
                        numbered_option?
                    };
                    let slot = selected.get_mut(index)?;
                    *slot = !*slot;
                    self.skipped[field] = false;
                    self.confirmed[field] = false;
                    *cursor = index;
                    self.error = None;
                }
                _ => {}
            },
            (_, FieldState::Boolean { value }) => {
                match key.code {
                    KeyCode::Enter => return self.try_submit(form),
                    KeyCode::Up | KeyCode::Down | KeyCode::Char(' ') => *value = !*value,
                    KeyCode::Char('y' | 'Y' | '1') => *value = true,
                    KeyCode::Char('n' | 'N' | '2') => *value = false,
                    _ => return None,
                }
                self.skipped[field] = false;
                self.confirmed[field] = false;
                self.error = None;
            }
            (_, state @ FieldState::Text { .. }) => {
                if key.code == KeyCode::Enter {
                    return self.try_submit(form);
                }
                edit_text(state, key);
                self.skipped[field] = false;
                self.confirmed[field] = false;
                self.error = None;
            }
            _ => {}
        }
        None
    }

    fn try_submit(&mut self, form: &ElicitationForm) -> Option<ElicitationCommand> {
        if let Some(&index) = self.questions.get(self.focused_question) {
            let field = &form.fields[index];
            let result = validate_field(field, &self.fields[index]);
            if self.skipped[index] && !matches!(result, Ok(None)) {
                self.error = Some("Choose or enter an answer".to_owned());
                return None;
            }
            let custom = Self::custom_field(form, index).filter(|_| {
                matches!(&result, Ok(Some(ElicitationValue::String(value))) if Some(value.as_str()) == Self::custom_option(form, index))
            });
            let answer = match custom {
                Some(note) => validate_field(&form.fields[note], &self.fields[note]),
                None => result,
            };
            self.confirmed[index] = match answer {
                Ok(Some(ElicitationValue::String(text))) => !text.trim().is_empty(),
                Ok(Some(_)) => true,
                Ok(None) => custom.is_none(),
                Err(error) => {
                    self.error = Some(error);
                    return None;
                }
            };
            if !self.confirmed[index] {
                self.error = Some("Enter an answer".to_owned());
                return None;
            }
            let count = self.questions.len();
            if let Some(next) = (1..count)
                .map(|offset| (self.focused_question + offset) % count)
                .find(|&question| !self.confirmed[self.questions[question]])
            {
                self.focused_question = next;
                self.error = None;
                return None;
            }
        }
        let mut values = BTreeMap::new();
        for (question, &index) in self.questions.iter().enumerate() {
            let field = &form.fields[index];
            match validate_field(field, &self.fields[index]) {
                Ok(Some(value)) => {
                    if let Some(custom) = Self::custom_field(form, index)
                        && matches!(&value, ElicitationValue::String(value) if Some(value.as_str()) == Self::custom_option(form, index))
                    {
                        let note = &form.fields[custom];
                        match validate_field(note, &self.fields[custom]) {
                            Ok(Some(answer)) => {
                                values.insert(note.name.clone(), answer);
                            }
                            Ok(None) => {
                                self.focused_question = question;
                                self.error = Some("Enter a custom answer".to_owned());
                                return None;
                            }
                            Err(message) => {
                                self.focused_question = question;
                                self.error = Some(message);
                                return None;
                            }
                        }
                    }
                    values.insert(field.name.clone(), value);
                }
                Ok(None) => {}
                Err(message) => {
                    self.focused_question = question;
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

fn move_option(cursor: usize, count: usize, key: KeyCode) -> usize {
    if matches!(key, KeyCode::Up | KeyCode::Char('k')) {
        (cursor + count - 1) % count
    } else {
        (cursor + 1) % count
    }
}

fn edit_text(state: &mut FieldState, key: KeyEvent) {
    let FieldState::Text { value, cursor } = state else {
        return;
    };
    match key.code {
        KeyCode::Left => *cursor = cursor.saturating_sub(1),
        KeyCode::Right => *cursor = (*cursor + 1).min(value.chars().count()),
        KeyCode::Home => *cursor = 0,
        KeyCode::End => *cursor = value.chars().count(),
        KeyCode::Backspace if *cursor > 0 => {
            value.replace_range(
                char_to_byte_index(value, *cursor - 1)..char_to_byte_index(value, *cursor),
                "",
            );
            *cursor -= 1;
        }
        KeyCode::Delete if *cursor < value.chars().count() => {
            value.replace_range(
                char_to_byte_index(value, *cursor)..char_to_byte_index(value, *cursor + 1),
                "",
            );
        }
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            value.insert(char_to_byte_index(value, *cursor), character);
            *cursor += 1;
        }
        _ => {}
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
}

impl ElicitationPrompt {
    pub(super) fn new(request: &ElicitationRequest, state: &ElicitationState, width: u16) -> Self {
        let text_width = width.saturating_sub(2);
        let mut lines = vec![Line::default()];
        let mut focus_line = 1;

        match (&request.mode, &state.mode) {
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
            }
            (ElicitationMode::Form(form), ElicitationModeState::Form(form_state)) => {
                if form_state.questions.len() > 1 {
                    lines.push(Line::styled(
                        format!(
                            "{} of {}",
                            form_state.focused_question + 1,
                            form_state.questions.len()
                        ),
                        Style::default().fg(Color::Gray),
                    ));
                }
                let focused = form_state
                    .questions
                    .get(form_state.focused_question)
                    .copied();
                let title = focused
                    .map(|index| form.fields[index].label())
                    .or(form.title.as_deref())
                    .unwrap_or(&request.message);
                push_wrapped(
                    &mut lines,
                    title,
                    text_width,
                    Style::default().fg(Color::Blue),
                );
                if let Some(index) = focused {
                    let field = &form.fields[index];
                    if let Some(description) = &field.description {
                        push_wrapped(
                            &mut lines,
                            description,
                            text_width,
                            Style::default().fg(Color::Gray),
                        );
                    }
                    lines.push(Line::default());
                    focus_line = render_answer(
                        &mut lines,
                        field,
                        &form_state.fields[index],
                        FormState::custom_option(form, index).zip(
                            FormState::custom_field(form, index).map(|note| {
                                (
                                    is_secret_field(&form.fields[note].kind),
                                    &form_state.fields[note],
                                )
                            }),
                        ),
                        text_width,
                    );
                }
                if let Some(error) = &form_state.error {
                    push_wrapped(
                        &mut lines,
                        error,
                        text_width,
                        Style::default().fg(Color::Red),
                    );
                    focus_line = lines.len() - 1;
                }
            }
            _ => {}
        }
        lines.push(Line::default());

        Self { lines, focus_line }
    }

    pub(super) fn height(&self) -> u16 {
        self.lines.len().min(usize::from(u16::MAX)) as u16
    }

    pub(super) fn draw(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        if area.is_empty() {
            return;
        }
        let body_height = usize::from(area.height);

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
        let first_text_row = lines.iter().position(|line| !line.to_string().is_empty());
        let marker_lines = (0..area.height)
            .map(|row| {
                let row_index = usize::from(row);
                if first_text_row.is_some_and(|first| row_index >= first) {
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
            area.x.saturating_add(2),
            area.y,
            area.width.saturating_sub(2),
            area.height,
        );
        frame.render_widget(Paragraph::new(lines), text_area);
    }
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, text: &str, width: u16, style: Style) {
    let text = strip_ansi_escapes::strip_str(text);
    for line in text.lines() {
        lines.extend(
            wrap_with_indent(line, width, "", "")
                .into_iter()
                .map(|wrapped| Line::styled(wrapped, style)),
        );
    }
}

fn is_secret_field(kind: &ElicitationFieldKind) -> bool {
    matches!(kind, ElicitationFieldKind::Text { secret: true, .. })
}

fn mask_secret(value: &str) -> String {
    "•".repeat(value.chars().count())
}

fn render_answer(
    lines: &mut Vec<Line<'static>>,
    field: &ElicitationField,
    state: &FieldState,
    custom_option: Option<(&str, (bool, &FieldState))>,
    width: u16,
) -> usize {
    let mut focused = lines.len();
    match (&field.kind, state) {
        (
            ElicitationFieldKind::SingleSelect { options, .. },
            FieldState::SingleSelect { cursor, .. },
        ) => {
            for (index, option) in options.iter().enumerate() {
                let active = *cursor == index;
                if active {
                    focused = lines.len();
                }
                if let Some((_, (secret, note @ FieldState::Text { value, .. }))) =
                    custom_option.filter(|(key, _)| *key == option.value)
                {
                    if value.is_empty() {
                        let marker = if active { "› " } else { "  " };
                        lines.push(Line::from(vec![
                            Span::styled(
                                marker,
                                Style::default()
                                    .fg(Color::Blue)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled("Other…", Style::default().fg(Color::DarkGray)),
                        ]));
                    } else if active {
                        render_text(lines, note, secret);
                    } else {
                        let preview = if secret {
                            mask_secret(value)
                        } else {
                            value.clone()
                        };
                        lines.push(Line::from(format!(
                            "  {}",
                            ellipsis_line(&preview, width.saturating_sub(2))
                        )));
                    }
                } else {
                    render_option(lines, &option.title, active, width);
                }
            }
        }
        (
            ElicitationFieldKind::MultiSelect { options, .. },
            FieldState::MultiSelect { cursor, selected },
        ) => {
            for (index, option) in options.iter().enumerate() {
                let label = if selected[index] {
                    format!("✓ {}", option.title)
                } else {
                    option.title.clone()
                };
                if *cursor == index {
                    focused = lines.len();
                }
                render_option(lines, &label, *cursor == index, width);
            }
        }
        (_, FieldState::Boolean { value }) => {
            render_option(lines, "Yes", *value, width);
            render_option(lines, "No", !*value, width);
            if !*value {
                focused = lines.len() - 1;
            }
        }
        (kind, FieldState::Text { .. }) => render_text(lines, state, is_secret_field(kind)),
        _ => {}
    }
    focused
}

fn render_option(lines: &mut Vec<Line<'static>>, title: &str, focused: bool, width: u16) {
    let marker_style = if focused {
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title_style = if focused {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let prefix = if focused { "› " } else { "  " };
    let label = strip_ansi_escapes::strip_str(title).replace(['\r', '\n'], " ");
    let mut wrapped = wrap_with_indent(&label, width.saturating_sub(2), "", "").into_iter();
    if let Some(first) = wrapped.next() {
        lines.push(Line::from(vec![
            Span::styled(prefix, marker_style),
            Span::styled(first, title_style),
        ]));
        lines.extend(wrapped.map(|line| Line::styled(format!("  {line}"), title_style)));
    }
}

fn render_text(lines: &mut Vec<Line<'static>>, state: &FieldState, secret: bool) {
    let FieldState::Text { value, cursor } = state else {
        return;
    };
    let masked;
    let display = if secret {
        masked = mask_secret(value);
        masked.as_str()
    } else {
        value.as_str()
    };
    let (before, after) = display.split_at(char_to_byte_index(display, *cursor));
    let (character, rest) = after
        .chars()
        .next()
        .map_or((" ", ""), |character| after.split_at(character.len_utf8()));
    lines.push(Line::from(vec![
        Span::styled(
            "› ",
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(before.to_owned()),
        Span::styled(
            character.to_owned(),
            Style::default().add_modifier(Modifier::REVERSED),
        ),
        Span::raw(rest.to_owned()),
    ]));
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
            blocks_turn: true,
            message: "Choose how to configure the deployment".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                custom_answers: Default::default(),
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

        assert!(state.handle_key(&request, key(KeyCode::Down)).is_none());
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());

        // US is checked by default. Select EU as well.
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
        let mut request = sample_form_request();
        let ElicitationMode::Form(form) = &mut request.mode else {
            unreachable!()
        };
        form.fields.truncate(2);
        let mut state = ElicitationState::for_request(&request);

        for code in [
            KeyCode::Char('9'),
            KeyCode::Char('2'),
            KeyCode::Enter,
            KeyCode::Char('2'),
        ] {
            assert!(state.handle_key(&request, key(code)).is_none());
        }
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
    fn displays_one_question_at_a_time() {
        let mut request = sample_form_request();
        let ElicitationMode::Form(form) = &mut request.mode else {
            unreachable!();
        };
        form.fields.truncate(2);
        let mut state = ElicitationState::for_request(&request);

        let prompt = |state: &ElicitationState| {
            ElicitationPrompt::new(&request, state, 60)
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let first = prompt(&state);
        assert!(first.contains("1 of 2"));
        assert!(first.lines().any(|line| line == "› Staging"));
        assert!(first.lines().any(|line| line == "  Production"));
        assert!(!first.contains("2 of 2"));
        assert!(!first.contains("enter"));
        assert!(state.handle_key(&request, key(KeyCode::Right)).is_none());
        assert!(prompt(&state).contains("2 of 2"));
        assert!(!prompt(&state).contains("Staging"));
        assert!(state.handle_key(&request, key(KeyCode::Left)).is_none());
        assert_eq!(prompt(&state), first);
    }

    #[test]
    fn omits_optional_text_when_confirmed_empty() {
        let mut request = sample_form_request();
        let ElicitationMode::Form(form) = &mut request.mode else {
            unreachable!();
        };
        form.fields.truncate(1);
        form.fields.push(sample_text_field());

        let mut state = ElicitationState::for_request(&request);
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
        let Some(ElicitationCommand::Respond(ElicitationAction::Accept(values))) =
            state.handle_key(&request, key(KeyCode::Enter))
        else {
            panic!("expected a submitted form");
        };
        assert_eq!(values.len(), 1);
        assert_eq!(
            values.get("env"),
            Some(&ElicitationValue::String("staging".into()))
        );
    }

    #[test]
    fn displays_one_question_and_edits_the_other_option() {
        let mut request = sample_form_request();
        let ElicitationMode::Form(form) = &mut request.mode else {
            unreachable!();
        };
        let ElicitationFieldKind::SingleSelect { options, .. } = &mut form.fields[0].kind else {
            unreachable!();
        };
        options.push(t2code_harness::ElicitationOption {
            value: "custom".to_owned(),
            title: "custom".to_owned(),
        });
        form.fields.truncate(2);
        let mut note = sample_text_field();
        note.name = "env_note".to_owned();
        form.fields.push(note);
        form.custom_answers.insert(
            "env".to_owned(),
            t2code_harness::ElicitationCustomAnswer {
                option_value: "custom".to_owned(),
                field_name: "env_note".to_owned(),
            },
        );
        let mut state = ElicitationState::for_request(&request);

        let prompt = |state: &ElicitationState| {
            ElicitationPrompt::new(&request, state, 60)
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let first = prompt(&state);
        assert!(first.contains("1 of 2"));
        assert!(first.lines().any(|line| line == "› Staging"));
        assert!(first.lines().any(|line| line == "  Other…"));
        let mut draft = ElicitationState::for_request(&request);
        assert!(draft.handle_key(&request, key(KeyCode::Up)).is_none());
        assert!(prompt(&draft).contains("› Other…"));
        assert_eq!(prompt(&draft).lines().count(), first.lines().count());
        assert!(draft.handle_key(&request, key(KeyCode::Enter)).is_none());
        for ch in "jk3".chars() {
            assert!(draft.handle_key(&request, key(KeyCode::Char(ch))).is_none());
        }
        assert!(prompt(&draft).contains("› jk3"));
        assert_eq!(prompt(&draft).lines().count(), first.lines().count());
        for code in [KeyCode::Down, KeyCode::Up, KeyCode::Right, KeyCode::Left] {
            assert!(draft.handle_key(&request, key(code)).is_none());
        }
        draft.handle_paste(&request, "Zed");
        assert!(prompt(&draft).contains("› jk3Zed"));
        assert!(draft.handle_key(&request, key(KeyCode::Right)).is_none());
        assert!(draft.handle_key(&request, key(KeyCode::Left)).is_none());
        assert!(draft.handle_key(&request, key(KeyCode::Enter)).is_none());
        assert!(prompt(&draft).contains("2 of 2"));
        assert!(!first.contains("2 of 2"));
        assert!(!first.contains("enter"));
        assert!(state.handle_key(&request, key(KeyCode::Right)).is_none());
        assert!(prompt(&state).contains("2 of 2"));
        assert!(!prompt(&state).contains("Staging"));
        assert!(state.handle_key(&request, key(KeyCode::Left)).is_none());

        assert!(
            state
                .handle_key(&request, key(KeyCode::Char('3')))
                .is_none()
        );
        state.handle_paste(&request, "Preview");
        assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
        assert!(prompt(&state).contains("2 of 2"));
        assert!(
            state
                .handle_key(&request, key(KeyCode::Char('2')))
                .is_none()
        );
        let Some(ElicitationCommand::Respond(ElicitationAction::Accept(values))) =
            state.handle_key(&request, key(KeyCode::Enter))
        else {
            panic!("expected a submitted form");
        };
        assert_eq!(
            values.get("env"),
            Some(&ElicitationValue::String("custom".into()))
        );
        assert_eq!(
            values.get("env_note"),
            Some(&ElicitationValue::String("Preview".into()))
        );
    }

    #[test]
    fn wrapped_options_align_with_the_label() {
        let mut lines = Vec::new();
        render_option(&mut lines, "Alpha Beta", true, 8);
        assert_eq!(lines[0].to_string(), "› Alpha");
        assert_eq!(lines[1].to_string(), "  Beta");
    }

    #[test]
    fn enter_confirms_only_the_current_default_and_wraps_to_skipped_questions() {
        let request = sample_form_request();
        let mut state = ElicitationState::for_request(&request);
        assert!(state.handle_key(&request, key(KeyCode::Right)).is_none());
        for expected in [3, 4, 1] {
            assert!(state.handle_key(&request, key(KeyCode::Enter)).is_none());
            let prompt = ElicitationPrompt::new(&request, &state, 60);
            assert_eq!(prompt.lines[1].to_string(), format!("{expected} of 4"));
        }
        assert!(state.handle_key(&request, key(KeyCode::Down)).is_none());
        assert!(matches!(
            state.handle_key(&request, key(KeyCode::Enter)),
            Some(ElicitationCommand::Respond(ElicitationAction::Accept(_)))
        ));
    }

    #[test]
    fn browsing_a_choice_then_skipping_it_does_not_confirm_it() {
        let mut request = sample_form_request();
        let ElicitationMode::Form(form) = &mut request.mode else {
            unreachable!()
        };
        form.fields = vec![form.fields[0].clone(); 3];
        for (index, field) in form.fields.iter_mut().enumerate() {
            field.name = format!("question_{index}");
        }
        let mut state = ElicitationState::for_request(&request);
        for code in [
            KeyCode::Down,
            KeyCode::Right,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Enter,
        ] {
            assert!(state.handle_key(&request, key(code)).is_none());
        }
        let prompt = ElicitationPrompt::new(&request, &state, 60);
        assert_eq!(prompt.lines[1].to_string(), "1 of 3");
        assert!(
            state
                .handle_key(&request, key(KeyCode::Char(' ')))
                .is_none()
        );
        let Some(ElicitationCommand::Respond(ElicitationAction::Accept(values))) =
            state.handle_key(&request, key(KeyCode::Enter))
        else {
            panic!("expected all three answers");
        };
        assert_eq!(values.len(), 3);
    }

    fn sample_text_field() -> ElicitationField {
        ElicitationField {
            name: "text".to_owned(),
            title: None,
            description: None,
            required: false,
            kind: ElicitationFieldKind::Text {
                default: None,
                min_length: None,
                max_length: None,
                pattern: None,
                format: None,
                secret: false,
            },
        }
    }

    #[test]
    fn validates_constraints_before_submitting() {
        let request = ElicitationRequest {
            id: "q-2".to_owned(),
            blocks_turn: true,
            message: "Contact".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                custom_answers: Default::default(),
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
                        secret: false,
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
            blocks_turn: true,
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
        assert!(!rendered.contains("open o"));
        assert!(!rendered.contains("confirm y"));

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

    #[test]
    fn masks_secret_text_while_editing_and_submits_real_value() {
        let request = ElicitationRequest {
            id: "q-secret".to_owned(),
            blocks_turn: true,
            message: "Credentials".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                custom_answers: Default::default(),
                title: None,
                description: None,
                fields: vec![ElicitationField {
                    name: "api_key".to_owned(),
                    title: Some("API key".to_owned()),
                    description: None,
                    required: true,
                    kind: ElicitationFieldKind::Text {
                        default: None,
                        min_length: None,
                        max_length: None,
                        pattern: None,
                        format: None,
                        secret: true,
                    },
                }],
            }),
        };
        let mut state = ElicitationState::for_request(&request);
        let render = |state: &ElicitationState| {
            ElicitationPrompt::new(&request, state, 60)
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };

        for ch in "sk-12".chars() {
            assert!(state.handle_key(&request, key(KeyCode::Char(ch))).is_none());
        }
        state.handle_paste(&request, "34");
        let rendered = render(&state);
        assert!(rendered.contains("› ••••••• "));
        assert!(!rendered.contains("sk-1234"));

        // Moving the cursor back inside the secret still renders only mask characters.
        assert!(state.handle_key(&request, key(KeyCode::Left)).is_none());
        let mid_cursor = render(&state);
        assert!(mid_cursor.contains("› •••••••"));
        assert!(!mid_cursor.contains('4'));

        let Some(ElicitationCommand::Respond(ElicitationAction::Accept(values))) =
            state.handle_key(&request, key(KeyCode::Enter))
        else {
            panic!("expected Accept response");
        };
        assert_eq!(
            values.get("api_key"),
            Some(&ElicitationValue::String("sk-1234".to_owned()))
        );
    }

    #[test]
    fn masks_secret_custom_answer_in_preview() {
        let request = ElicitationRequest {
            id: "q-secret-custom".to_owned(),
            blocks_turn: true,
            message: "Auth".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                title: None,
                description: None,
                fields: vec![
                    ElicitationField {
                        name: "method".to_owned(),
                        title: Some("Method".to_owned()),
                        description: None,
                        required: true,
                        kind: ElicitationFieldKind::SingleSelect {
                            options: vec![
                                ElicitationOption {
                                    value: "env".to_owned(),
                                    title: "Use env".to_owned(),
                                },
                                ElicitationOption {
                                    value: "token".to_owned(),
                                    title: "Token".to_owned(),
                                },
                            ],
                            default: Some("env".to_owned()),
                        },
                    },
                    ElicitationField {
                        name: "token_value".to_owned(),
                        title: None,
                        description: None,
                        required: false,
                        kind: ElicitationFieldKind::Text {
                            default: None,
                            min_length: None,
                            max_length: None,
                            pattern: None,
                            format: None,
                            secret: true,
                        },
                    },
                ],
                custom_answers: BTreeMap::from([(
                    "method".to_owned(),
                    t2code_harness::ElicitationCustomAnswer {
                        option_value: "token".to_owned(),
                        field_name: "token_value".to_owned(),
                    },
                )]),
            }),
        };
        let mut state = ElicitationState::for_request(&request);
        assert!(state.handle_key(&request, key(KeyCode::Down)).is_none());
        state.handle_paste(&request, "topsecret");
        // Move focus away from the custom option to render its inactive preview.
        assert!(state.handle_key(&request, key(KeyCode::Up)).is_none());

        let rendered = ElicitationPrompt::new(&request, &state, 60)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("  •••••••••"));
        assert!(!rendered.contains("topsecret"));
    }

    #[test]
    fn changing_boolean_answer_clears_validation_error() {
        let request = sample_form_request();
        let mut state = ElicitationState::for_request(&request);
        let render = |state: &ElicitationState| {
            ElicitationPrompt::new(&request, state, 60)
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Focus the trailing boolean field, skip it, return to it, then try Enter.
        for code in [KeyCode::Left, KeyCode::Right, KeyCode::Left, KeyCode::Enter] {
            assert!(state.handle_key(&request, key(code)).is_none());
        }
        assert!(render(&state).contains("Choose or enter an answer"));

        assert!(
            state
                .handle_key(&request, key(KeyCode::Char('n')))
                .is_none()
        );
        assert!(!render(&state).contains("Choose or enter an answer"));
    }
}
