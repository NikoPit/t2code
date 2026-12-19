use std::collections::BTreeMap;

/// A structured input request sent by a harness backend during a run.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationRequest {
    pub id: String,
    pub message: String,
    /// Whether the agent pauses its work until this request is answered.
    pub blocks_turn: bool,
    pub mode: ElicitationMode,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationMode {
    Form(ElicitationForm),
    Url(ElicitationUrl),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElicitationUrl {
    pub elicitation_id: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationForm {
    pub title: Option<String>,
    pub description: Option<String>,
    pub fields: Vec<ElicitationField>,
    /// Maps a choice field to its custom answer configuration.
    pub custom_answers: BTreeMap<String, ElicitationCustomAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElicitationCustomAnswer {
    pub option_value: String,
    pub field_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationField {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub kind: ElicitationFieldKind,
}

impl ElicitationField {
    pub fn label(&self) -> &str {
        self.title
            .as_deref()
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElicitationOption {
    pub value: String,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElicitationStringFormat {
    Email,
    Uri,
    Date,
    DateTime,
}

impl ElicitationStringFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Uri => "uri",
            Self::Date => "YYYY-MM-DD",
            Self::DateTime => "ISO 8601 date-time",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationFieldKind {
    Text {
        default: Option<String>,
        min_length: Option<u32>,
        max_length: Option<u32>,
        pattern: Option<String>,
        format: Option<ElicitationStringFormat>,
        /// Whether sensitive values should be masked in the UI while editing and in previews.
        secret: bool,
    },
    SingleSelect {
        options: Vec<ElicitationOption>,
        default: Option<String>,
    },
    MultiSelect {
        options: Vec<ElicitationOption>,
        default: Vec<String>,
        min_items: Option<u64>,
        max_items: Option<u64>,
    },
    Integer {
        default: Option<i64>,
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    Number {
        default: Option<f64>,
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
    Boolean {
        default: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationValue {
    String(String),
    Integer(i64),
    Number(f64),
    Boolean(bool),
    StringArray(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationAction {
    Accept(BTreeMap<String, ElicitationValue>),
    Decline,
    Cancel,
}

/// An elicitation response sent from a [`crate::SessionHandle`] to its backend.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationResponse {
    pub id: String,
    pub action: ElicitationAction,
}
