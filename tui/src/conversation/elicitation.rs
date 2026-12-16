use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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

use crate::{
    keys::{self, Binding, Key},
    wrapping::{ellipsis_line, wrap_with_indent},
};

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

/// What a key asks of the prompt that asks for a URL to be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlIntent {
    /// Opens the URL in the browser.
    Open,
    /// Answers the request without a value.
    Accept,
    Decline,
    /// Dismisses the request.
    Cancel,
}

/// The URL prompt's keys, in priority order.
///
/// The prompt holds no state for a binding to read, so its bindings share the unit context.
const URL_BINDINGS: &[Binding<UrlIntent, ()>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Esc), UrlIntent::Cancel),
    Binding::new(Key::plain(KeyCode::Char('o')), UrlIntent::Open),
    Binding::new(Key::plain(KeyCode::Char('O')), UrlIntent::Open),
    Binding::new(Key::plain(KeyCode::Char('y')), UrlIntent::Accept),
    Binding::new(Key::plain(KeyCode::Char('Y')), UrlIntent::Accept),
    Binding::new(Key::AnyModifiers(KeyCode::Enter), UrlIntent::Accept),
    Binding::new(Key::plain(KeyCode::Char('n')), UrlIntent::Decline),
    Binding::new(Key::plain(KeyCode::Char('N')), UrlIntent::Decline),
];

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
        match (&request.mode, &mut self.mode) {
            (ElicitationMode::Url(url), ElicitationModeState::Url(_)) => {
                let intent = keys::resolve(URL_BINDINGS, key, &())?;
                Some(match intent {
                    UrlIntent::Open => ElicitationCommand::OpenUrl(url.url.clone()),
                    UrlIntent::Accept => respond(ElicitationAction::Accept(BTreeMap::new())),
                    UrlIntent::Decline => respond(ElicitationAction::Decline),
                    UrlIntent::Cancel => respond(ElicitationAction::Cancel),
                })
            }
            (ElicitationMode::Form(form), ElicitationModeState::Form(state)) => {
                state.handle_key(form, key)
            }
            _ => None,
        }
    }
}

/// The command that answers the request with `action`.
fn respond(action: ElicitationAction) -> ElicitationCommand {
    ElicitationCommand::Respond(action)
}

/// What a key asks of a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormIntent {
    /// Answers the request with what the questions hold.
    Submit,
    /// Answers the request with a decline.
    Decline,
    /// Answers the request with a cancel.
    Cancel,
    /// Claims the key without changing anything, for the chords a form does not use.
    Ignore,
    /// Focuses the next question, wrapping around to the first.
    NextQuestion,
    /// Focuses the previous question, wrapping around to the last.
    PreviousQuestion,
    /// Moves a multi select's cursor `step` entries through its options.
    MoveCursor(i8),
    /// Moves a single select's cursor `step` entries through its options and takes the option
    /// it lands on.
    MoveChoice(i8),
    /// Toggles the option the cursor is on.
    Toggle,
    /// Toggles the option that number names, counting from zero.
    ToggleNumbered(usize),
    /// Takes the option the cursor is on.
    Choose,
    /// Takes the option that number names, counting from zero.
    ChooseNumbered(usize),
    /// Takes the option the cursor is on and answers the question with it.
    ChooseAndSubmit,
    /// Turns a boolean answer around.
    ToggleValue,
    /// Answers a boolean question with that value.
    SetValue(bool),
    /// Edits the text field the key reaches.
    Edit(TextEdit),
}

/// What a key does to a text field it reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextEdit {
    /// Moves the cursor one character towards the start.
    Left,
    /// Moves the cursor one character towards the end.
    Right,
    /// Moves the cursor to the start of the value.
    Start,
    /// Moves the cursor to the end of the value.
    End,
    /// Deletes the character before the cursor.
    Backspace,
    /// Deletes the character under the cursor.
    Delete,
    /// Inserts the character the key carries.
    Insert,
}

/// The state a form binding depends on.
#[derive(Debug, Clone, Copy)]
struct FormContext {
    /// The form asks more than one question, so the keys that step between them apply instead
    /// of a field's own cursor keys.
    several: bool,
    /// The question at hand was left unanswered by stepping away from it.
    skipped: bool,
    /// The question at hand lists entries for its cursor keys to move through.
    cursorable: bool,
}

fn several(context: &FormContext) -> bool {
    context.several
}

fn skipped(context: &FormContext) -> bool {
    context.skipped
}

fn cursorable(context: &FormContext) -> bool {
    context.cursorable
}

/// A key that holds CONTROL, whatever else is held with it.
fn control(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

/// Enter with CONTROL, which answers the whole request as Ctrl+S does.
fn control_enter(key: KeyEvent) -> bool {
    key.code == KeyCode::Enter && control(key)
}

/// The keys every question of a form answers to, in priority order.
///
/// Esc dismisses the whole request and the ctrl chords answer it, and the other ctrl chords are
/// claimed here so that a field never sees them. Tab and Right step forward through the
/// questions, and Left and BackTab step back once there is more than one, so that a lone
/// question keeps its arrow keys for its own cursor. Enter on a question that was left
/// unanswered answers it as it stands instead of answering it again.
const FORM_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Esc), FormIntent::Cancel),
    Binding::new(
        Key::Exact(KeyCode::Char('d'), KeyModifiers::CONTROL),
        FormIntent::Decline,
    ),
    Binding::new(
        Key::Exact(KeyCode::Char('D'), KeyModifiers::CONTROL),
        FormIntent::Decline,
    ),
    Binding::new(
        Key::Exact(KeyCode::Char('s'), KeyModifiers::CONTROL),
        FormIntent::Submit,
    ),
    Binding::new(
        Key::Exact(KeyCode::Char('S'), KeyModifiers::CONTROL),
        FormIntent::Submit,
    ),
    Binding::new(Key::Rule(control_enter), FormIntent::Submit),
    Binding::new(Key::Rule(control), FormIntent::Ignore),
    Binding::new(
        Key::AnyModifiers(KeyCode::Left),
        FormIntent::PreviousQuestion,
    )
    .when(several),
    Binding::new(Key::AnyModifiers(KeyCode::Right), FormIntent::NextQuestion).when(several),
    Binding::new(
        Key::AnyModifiers(KeyCode::BackTab),
        FormIntent::PreviousQuestion,
    ),
    Binding::new(Key::AnyModifiers(KeyCode::Tab), FormIntent::NextQuestion),
    Binding::new(Key::AnyModifiers(KeyCode::Enter), FormIntent::Submit).when(skipped),
];

/// The keys a form that asks no question at all answers to.
const NO_QUESTION_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Enter), FormIntent::Submit),
    Binding::new(Key::AnyModifiers(KeyCode::Char('y')), FormIntent::Submit),
    Binding::new(Key::AnyModifiers(KeyCode::Char('Y')), FormIntent::Submit),
    Binding::new(Key::AnyModifiers(KeyCode::Char('n')), FormIntent::Decline),
    Binding::new(Key::AnyModifiers(KeyCode::Char('N')), FormIntent::Decline),
];

/// A text field's keys, in priority order: the editing keys, then Enter to answer with what
/// the field holds.
const TEXT_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(
        Key::AnyModifiers(KeyCode::Left),
        FormIntent::Edit(TextEdit::Left),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Right),
        FormIntent::Edit(TextEdit::Right),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Home),
        FormIntent::Edit(TextEdit::Start),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::End),
        FormIntent::Edit(TextEdit::End),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Backspace),
        FormIntent::Edit(TextEdit::Backspace),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Delete),
        FormIntent::Edit(TextEdit::Delete),
    ),
    Binding::new(Key::Character, FormIntent::Edit(TextEdit::Insert)),
    Binding::new(Key::AnyModifiers(KeyCode::Enter), FormIntent::Submit),
];

/// The keys of the note a custom option asks for, in priority order.
///
/// Up and Down still move the option cursor, which is how the other options come back into
/// reach; every other key reaches the note through [`TEXT_BINDINGS`].
const CUSTOM_ANSWER_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Up), FormIntent::MoveChoice(-1)),
    Binding::new(Key::AnyModifiers(KeyCode::Down), FormIntent::MoveChoice(1)),
];

/// A single select's keys, in priority order.
///
/// The cursor keys take the option they land on, because the cursor is what Enter answers with,
/// and the number keys take an option straight away. Enter answers the question instead when it
/// lists no option.
const SINGLE_SELECT_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Up), FormIntent::MoveChoice(-1)).when(cursorable),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('k')),
        FormIntent::MoveChoice(-1),
    )
    .when(cursorable),
    Binding::new(Key::AnyModifiers(KeyCode::Down), FormIntent::MoveChoice(1)).when(cursorable),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('j')),
        FormIntent::MoveChoice(1),
    )
    .when(cursorable),
    Binding::new(
        Key::AnyModifiers(KeyCode::Enter),
        FormIntent::ChooseAndSubmit,
    )
    .when(cursorable),
    Binding::new(Key::AnyModifiers(KeyCode::Enter), FormIntent::Submit),
    Binding::new(Key::AnyModifiers(KeyCode::Char(' ')), FormIntent::Choose),
    Binding::new(
        Key::plain(KeyCode::Char('1')),
        FormIntent::ChooseNumbered(0),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('2')),
        FormIntent::ChooseNumbered(1),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('3')),
        FormIntent::ChooseNumbered(2),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('4')),
        FormIntent::ChooseNumbered(3),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('5')),
        FormIntent::ChooseNumbered(4),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('6')),
        FormIntent::ChooseNumbered(5),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('7')),
        FormIntent::ChooseNumbered(6),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('8')),
        FormIntent::ChooseNumbered(7),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('9')),
        FormIntent::ChooseNumbered(8),
    ),
];

/// A multi select's keys, in priority order.
///
/// The cursor keys only move the cursor here, since the toggles are what the question answers
/// with, and the number keys toggle an option straight away.
const MULTI_SELECT_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Up), FormIntent::MoveCursor(-1)).when(cursorable),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('k')),
        FormIntent::MoveCursor(-1),
    )
    .when(cursorable),
    Binding::new(Key::AnyModifiers(KeyCode::Down), FormIntent::MoveCursor(1)).when(cursorable),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('j')),
        FormIntent::MoveCursor(1),
    )
    .when(cursorable),
    Binding::new(Key::AnyModifiers(KeyCode::Enter), FormIntent::Submit),
    Binding::new(Key::AnyModifiers(KeyCode::Char(' ')), FormIntent::Toggle),
    Binding::new(
        Key::plain(KeyCode::Char('1')),
        FormIntent::ToggleNumbered(0),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('2')),
        FormIntent::ToggleNumbered(1),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('3')),
        FormIntent::ToggleNumbered(2),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('4')),
        FormIntent::ToggleNumbered(3),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('5')),
        FormIntent::ToggleNumbered(4),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('6')),
        FormIntent::ToggleNumbered(5),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('7')),
        FormIntent::ToggleNumbered(6),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('8')),
        FormIntent::ToggleNumbered(7),
    ),
    Binding::new(
        Key::plain(KeyCode::Char('9')),
        FormIntent::ToggleNumbered(8),
    ),
];

/// A boolean question's keys, in priority order.
const BOOLEAN_BINDINGS: &[Binding<FormIntent, FormContext>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Enter), FormIntent::Submit),
    Binding::new(Key::AnyModifiers(KeyCode::Up), FormIntent::ToggleValue),
    Binding::new(Key::AnyModifiers(KeyCode::Down), FormIntent::ToggleValue),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char(' ')),
        FormIntent::ToggleValue,
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('y')),
        FormIntent::SetValue(true),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('Y')),
        FormIntent::SetValue(true),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('1')),
        FormIntent::SetValue(true),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('n')),
        FormIntent::SetValue(false),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('N')),
        FormIntent::SetValue(false),
    ),
    Binding::new(
        Key::AnyModifiers(KeyCode::Char('2')),
        FormIntent::SetValue(false),
    ),
];

/// Which field takes a key, and therefore which table it is looked up in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    /// The form asks no question, so only the answers to the request as a whole are left.
    NoQuestion,
    /// A text field, which is also how an integer or a number is asked for.
    Text,
    /// The note a custom option asks for: it takes the typing, while Up and Down keep moving
    /// the cursor of the select it belongs to.
    CustomNote,
    SingleSelect,
    MultiSelect,
    Boolean,
}

/// The intent `key` carries in the form: the one every question answers to first, then the one
/// the field that takes the key declares.
fn resolve_intent(kind: InputKind, key: KeyEvent, context: &FormContext) -> Option<FormIntent> {
    if let Some(intent) = keys::resolve(FORM_BINDINGS, key, context) {
        return Some(intent);
    }
    match kind {
        InputKind::NoQuestion => keys::resolve(NO_QUESTION_BINDINGS, key, context),
        InputKind::Text => keys::resolve(TEXT_BINDINGS, key, context),
        InputKind::CustomNote => keys::resolve(CUSTOM_ANSWER_BINDINGS, key, context)
            .or_else(|| keys::resolve(TEXT_BINDINGS, key, context)),
        InputKind::SingleSelect => keys::resolve(SINGLE_SELECT_BINDINGS, key, context),
        InputKind::MultiSelect => keys::resolve(MULTI_SELECT_BINDINGS, key, context),
        InputKind::Boolean => keys::resolve(BOOLEAN_BINDINGS, key, context),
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
        let intent = resolve_intent(self.input_kind(form), key, &self.context(form))?;
        self.apply(form, intent, key)
    }

    /// The field the focused question asks about.
    fn focused(&self) -> Option<usize> {
        self.questions.get(self.focused_question).copied()
    }

    /// The state a key on the form is resolved against.
    fn context(&self, form: &ElicitationForm) -> FormContext {
        let focused = self.focused();
        FormContext {
            several: self.questions.len() > 1,
            skipped: focused.is_some_and(|field| self.skipped[field]),
            cursorable: focused.is_some_and(|field| entry_count(&form.fields[field].kind) > 0),
        }
    }

    /// Which table a key is looked up in.
    fn input_kind(&self, form: &ElicitationForm) -> InputKind {
        let Some(field) = self.focused() else {
            return InputKind::NoQuestion;
        };
        if self.input_field(form) != field {
            return InputKind::CustomNote;
        }
        match &self.fields[field] {
            FieldState::Text { .. } => InputKind::Text,
            FieldState::SingleSelect { .. } => InputKind::SingleSelect,
            FieldState::MultiSelect { .. } => InputKind::MultiSelect,
            FieldState::Boolean { .. } => InputKind::Boolean,
        }
    }

    /// Applies the intent a key carries and returns the command the form asks the loop for.
    fn apply(
        &mut self,
        form: &ElicitationForm,
        intent: FormIntent,
        key: KeyEvent,
    ) -> Option<ElicitationCommand> {
        match intent {
            FormIntent::Submit => {
                self.take_custom_choice(form);
                self.try_submit(form)
            }
            FormIntent::Decline => Some(respond(ElicitationAction::Decline)),
            FormIntent::Cancel => Some(respond(ElicitationAction::Cancel)),
            FormIntent::Ignore => None,
            FormIntent::NextQuestion => {
                self.focus_question(1);
                None
            }
            FormIntent::PreviousQuestion => {
                self.focus_question(-1);
                None
            }
            FormIntent::MoveCursor(step) => {
                self.move_cursor(form, step);
                None
            }
            FormIntent::MoveChoice(step) => {
                self.move_choice(form, step);
                None
            }
            FormIntent::Toggle => {
                self.toggle(self.cursor());
                None
            }
            FormIntent::ToggleNumbered(index) => {
                self.toggle(index);
                None
            }
            FormIntent::Choose => {
                self.choose(form, self.cursor());
                None
            }
            FormIntent::ChooseNumbered(index) => {
                self.choose(form, index);
                None
            }
            FormIntent::ChooseAndSubmit => {
                if self.choose(form, self.cursor()) {
                    self.try_submit(form)
                } else {
                    None
                }
            }
            FormIntent::ToggleValue => {
                self.answer_boolean(None);
                None
            }
            FormIntent::SetValue(value) => {
                self.answer_boolean(Some(value));
                None
            }
            FormIntent::Edit(edit) => {
                self.edit(form, edit, key);
                None
            }
        }
    }

    /// Focuses the question `step` places away, wrapping around, and marks the one left behind
    /// as skipped unless it was answered.
    fn focus_question(&mut self, step: i8) {
        let count = self.questions.len();
        if count == 0 {
            return;
        }
        let index = (self.focused_question as isize + isize::from(step)).rem_euclid(count as isize)
            as usize;
        let current = self.questions[self.focused_question];
        if index != self.focused_question && !self.confirmed[current] {
            self.skipped[current] = true;
        }
        self.focused_question = index;
        self.error = None;
    }

    /// The option the focused field's cursor is on.
    fn cursor(&self) -> usize {
        match self.focused().map(|field| &self.fields[field]) {
            Some(
                FieldState::SingleSelect { cursor, .. } | FieldState::MultiSelect { cursor, .. },
            ) => *cursor,
            _ => 0,
        }
    }

    /// Moves a multi select's cursor `step` entries through its options, leaving the toggles
    /// alone.
    fn move_cursor(&mut self, form: &ElicitationForm, step: i8) {
        let Some(field) = self.focused() else {
            return;
        };
        let count = entry_count(&form.fields[field].kind);
        let FieldState::MultiSelect { cursor, .. } = &mut self.fields[field] else {
            return;
        };
        *cursor = move_option(*cursor, count, step);
    }

    /// Moves a single select's cursor `step` entries through its options and takes the option
    /// it lands on.
    fn move_choice(&mut self, form: &ElicitationForm, step: i8) {
        let Some(field) = self.focused() else {
            return;
        };
        let count = entry_count(&form.fields[field].kind);
        let FieldState::SingleSelect { cursor, selected } = &mut self.fields[field] else {
            return;
        };
        *cursor = move_option(*cursor, count, step);
        *selected = Some(*cursor);
        self.skipped[field] = false;
        self.confirmed[field] = false;
        self.error = None;
    }

    /// Takes the option at `index`, and reports whether the question lists that many options.
    fn choose(&mut self, form: &ElicitationForm, index: usize) -> bool {
        let Some(field) = self.focused() else {
            return false;
        };
        if index >= entry_count(&form.fields[field].kind) {
            return false;
        }
        let FieldState::SingleSelect { cursor, selected } = &mut self.fields[field] else {
            return false;
        };
        *cursor = index;
        *selected = Some(index);
        self.skipped[field] = false;
        self.confirmed[field] = false;
        self.error = None;
        true
    }

    /// Toggles the option at `index` of a multi select.
    fn toggle(&mut self, index: usize) {
        let Some(field) = self.focused() else {
            return;
        };
        let FieldState::MultiSelect { cursor, selected } = &mut self.fields[field] else {
            return;
        };
        let Some(chosen) = selected.get_mut(index) else {
            return;
        };
        *chosen = !*chosen;
        *cursor = index;
        self.skipped[field] = false;
        self.confirmed[field] = false;
        self.error = None;
    }

    /// Answers a boolean question with `answer`, or turns its answer around when there is none.
    fn answer_boolean(&mut self, answer: Option<bool>) {
        let Some(field) = self.focused() else {
            return;
        };
        let FieldState::Boolean { value } = &mut self.fields[field] else {
            return;
        };
        *value = answer.unwrap_or(!*value);
        self.skipped[field] = false;
        self.confirmed[field] = false;
    }

    /// Edits the text field the key reaches: the focused one, or the note a custom option asks
    /// for.
    fn edit(&mut self, form: &ElicitationForm, edit: TextEdit, key: KeyEvent) {
        let Some(field) = self.focused() else {
            return;
        };
        let input = self.input_field(form);
        if input != field {
            // The note is what its question answers with.
            self.take_custom_choice(form);
        }
        self.skipped[field] = false;
        edit_text(&mut self.fields[input], edit, key);
        self.confirmed[field] = false;
        self.error = None;
    }

    /// Takes the option a custom answer's note belongs to, and drops the mark that its question
    /// was left unanswered.
    ///
    /// The note is what such a question answers with, so both answering it and typing into it
    /// take the option the note belongs to.
    fn take_custom_choice(&mut self, form: &ElicitationForm) {
        let Some(field) = self.focused() else {
            return;
        };
        if self.input_field(form) == field {
            return;
        }
        if let FieldState::SingleSelect { cursor, selected } = &mut self.fields[field] {
            *selected = Some(*cursor);
        }
        self.skipped[field] = false;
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

/// The entries a field lists for its cursor to move through.
fn entry_count(kind: &ElicitationFieldKind) -> usize {
    match kind {
        ElicitationFieldKind::SingleSelect { options, .. }
        | ElicitationFieldKind::MultiSelect { options, .. } => options.len(),
        _ => 0,
    }
}

/// Moves `cursor` `step` entries through `count`, wrapping around.
///
/// `count` is never zero, because the bindings that ask for a move wait for a field that lists
/// entries.
fn move_option(cursor: usize, count: usize, step: i8) -> usize {
    (cursor as isize + isize::from(step)).rem_euclid(count as isize) as usize
}

/// Applies `edit` to the text field `state`, inserting the character `key` carries when the edit
/// asks for one.
fn edit_text(state: &mut FieldState, edit: TextEdit, key: KeyEvent) {
    let FieldState::Text { value, cursor } = state else {
        return;
    };
    match edit {
        TextEdit::Left => *cursor = cursor.saturating_sub(1),
        TextEdit::Right => *cursor = (*cursor + 1).min(value.chars().count()),
        TextEdit::Start => *cursor = 0,
        TextEdit::End => *cursor = value.chars().count(),
        TextEdit::Backspace => {
            if *cursor > 0 {
                value.replace_range(
                    char_to_byte_index(value, *cursor - 1)..char_to_byte_index(value, *cursor),
                    "",
                );
                *cursor -= 1;
            }
        }
        TextEdit::Delete => {
            if *cursor < value.chars().count() {
                value.replace_range(
                    char_to_byte_index(value, *cursor)..char_to_byte_index(value, *cursor + 1),
                    "",
                );
            }
        }
        TextEdit::Insert => {
            if let KeyCode::Char(character) = key.code {
                value.insert(char_to_byte_index(value, *cursor), character);
                *cursor += 1;
            }
        }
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
                            FormState::custom_field(form, index)
                                .map(|note| &form_state.fields[note]),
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

fn render_answer(
    lines: &mut Vec<Line<'static>>,
    field: &ElicitationField,
    state: &FieldState,
    custom_option: Option<(&str, &FieldState)>,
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
                if let Some((_, note @ FieldState::Text { value, .. })) =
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
                        render_text(lines, note);
                    } else {
                        lines.push(Line::from(format!(
                            "  {}",
                            ellipsis_line(value, width.saturating_sub(2))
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
        (_, FieldState::Text { .. }) => render_text(lines, state),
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

fn render_text(lines: &mut Vec<Line<'static>>, state: &FieldState) {
    let FieldState::Text { value, cursor } = state else {
        return;
    };
    let (before, after) = value.split_at(char_to_byte_index(value, *cursor));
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
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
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
    fn the_shared_keys_answer_before_the_field_that_takes_them() {
        let lone = FormContext {
            several: false,
            skipped: false,
            cursorable: true,
        };
        let bare = FormContext {
            cursorable: false,
            ..lone
        };
        let several = FormContext {
            several: true,
            ..lone
        };
        let skipped = FormContext {
            skipped: true,
            ..lone
        };
        for (kind, pressed, context, expected) in [
            // Every field answers to the shared keys.
            (
                InputKind::Text,
                key(KeyCode::Esc),
                lone,
                Some(FormIntent::Cancel),
            ),
            (
                InputKind::Boolean,
                ctrl(KeyCode::Char('d')),
                lone,
                Some(FormIntent::Decline),
            ),
            (
                InputKind::MultiSelect,
                ctrl(KeyCode::Char('s')),
                lone,
                Some(FormIntent::Submit),
            ),
            (
                InputKind::MultiSelect,
                ctrl(KeyCode::Char('q')),
                lone,
                Some(FormIntent::Ignore),
            ),
            (
                InputKind::Text,
                key(KeyCode::Tab),
                lone,
                Some(FormIntent::NextQuestion),
            ),
            (
                InputKind::Text,
                key(KeyCode::Right),
                several,
                Some(FormIntent::NextQuestion),
            ),
            (
                InputKind::Text,
                key(KeyCode::Left),
                several,
                Some(FormIntent::PreviousQuestion),
            ),
            (
                InputKind::Text,
                key(KeyCode::BackTab),
                several,
                Some(FormIntent::PreviousQuestion),
            ),
            // A question that was left unanswered answers as it stands, whatever it lists.
            (
                InputKind::SingleSelect,
                key(KeyCode::Enter),
                skipped,
                Some(FormIntent::Submit),
            ),
            // A text field keeps Left and Right for its cursor while it is the only question.
            (
                InputKind::Text,
                key(KeyCode::Left),
                lone,
                Some(FormIntent::Edit(TextEdit::Left)),
            ),
            (
                InputKind::Text,
                key(KeyCode::Right),
                lone,
                Some(FormIntent::Edit(TextEdit::Right)),
            ),
            (
                InputKind::Text,
                key(KeyCode::Home),
                lone,
                Some(FormIntent::Edit(TextEdit::Start)),
            ),
            (
                InputKind::Text,
                key(KeyCode::Char('x')),
                lone,
                Some(FormIntent::Edit(TextEdit::Insert)),
            ),
            (InputKind::Text, key(KeyCode::Up), lone, None),
            // A single select takes what its cursor lands on, and Enter answers with it.
            (
                InputKind::SingleSelect,
                key(KeyCode::Up),
                lone,
                Some(FormIntent::MoveChoice(-1)),
            ),
            (
                InputKind::SingleSelect,
                key(KeyCode::Down),
                lone,
                Some(FormIntent::MoveChoice(1)),
            ),
            (
                InputKind::SingleSelect,
                key(KeyCode::Enter),
                lone,
                Some(FormIntent::ChooseAndSubmit),
            ),
            (
                InputKind::SingleSelect,
                key(KeyCode::Enter),
                bare,
                Some(FormIntent::Submit),
            ),
            (
                InputKind::SingleSelect,
                key(KeyCode::Char(' ')),
                lone,
                Some(FormIntent::Choose),
            ),
            (
                InputKind::SingleSelect,
                key(KeyCode::Char('2')),
                lone,
                Some(FormIntent::ChooseNumbered(1)),
            ),
            (InputKind::SingleSelect, key(KeyCode::Left), lone, None),
            // A multi select only moves its cursor.
            (
                InputKind::MultiSelect,
                key(KeyCode::Down),
                lone,
                Some(FormIntent::MoveCursor(1)),
            ),
            (
                InputKind::MultiSelect,
                key(KeyCode::Char(' ')),
                lone,
                Some(FormIntent::Toggle),
            ),
            (
                InputKind::MultiSelect,
                key(KeyCode::Char('2')),
                lone,
                Some(FormIntent::ToggleNumbered(1)),
            ),
            (
                InputKind::MultiSelect,
                key(KeyCode::Enter),
                lone,
                Some(FormIntent::Submit),
            ),
            // A boolean takes its answer from its own keys.
            (
                InputKind::Boolean,
                key(KeyCode::Up),
                lone,
                Some(FormIntent::ToggleValue),
            ),
            (
                InputKind::Boolean,
                key(KeyCode::Char('n')),
                lone,
                Some(FormIntent::SetValue(false)),
            ),
            (
                InputKind::Boolean,
                key(KeyCode::Char('1')),
                lone,
                Some(FormIntent::SetValue(true)),
            ),
            (InputKind::Boolean, key(KeyCode::Char('x')), lone, None),
            // A custom option's note takes the typing while the arrows keep moving the select.
            (
                InputKind::CustomNote,
                key(KeyCode::Char('j')),
                lone,
                Some(FormIntent::Edit(TextEdit::Insert)),
            ),
            (
                InputKind::CustomNote,
                key(KeyCode::Up),
                lone,
                Some(FormIntent::MoveChoice(-1)),
            ),
            (
                InputKind::CustomNote,
                key(KeyCode::Enter),
                lone,
                Some(FormIntent::Submit),
            ),
            // A form without questions answers as a whole or not at all.
            (
                InputKind::NoQuestion,
                key(KeyCode::Char('y')),
                lone,
                Some(FormIntent::Submit),
            ),
            (
                InputKind::NoQuestion,
                key(KeyCode::Char('n')),
                lone,
                Some(FormIntent::Decline),
            ),
            (InputKind::NoQuestion, key(KeyCode::Up), lone, None),
        ] {
            assert_eq!(
                resolve_intent(kind, pressed, &context),
                expected,
                "{kind:?} {pressed:?} in {context:?}"
            );
        }
    }

    #[test]
    fn the_form_waits_for_presses() {
        let context = FormContext {
            several: true,
            skipped: false,
            cursorable: true,
        };
        let repeat = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        for kind in [
            InputKind::NoQuestion,
            InputKind::Text,
            InputKind::CustomNote,
            InputKind::SingleSelect,
            InputKind::MultiSelect,
            InputKind::Boolean,
        ] {
            for code in [KeyCode::Enter, KeyCode::Char('x'), KeyCode::Down] {
                assert_eq!(
                    resolve_intent(kind, repeat(code), &context),
                    None,
                    "{kind:?} {code:?}"
                );
            }
        }
    }
}
