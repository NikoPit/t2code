//! Wire types for the classic OpenCode HTTP API (`opencode serve`, v1.19.x).
//!
//! Only the fields the harness consumes are modelled. Everything the OpenAPI document types as an
//! open object is kept as [`serde_json::Value`] so unknown server payloads survive instead of
//! failing to deserialize, and unknown part types or statuses are preserved as tagged variants.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

/// A session, which is what t2code calls a thread.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Session {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    /// Set on the sessions the server creates for subagent work.
    #[serde(default, rename = "parentID")]
    pub(crate) parent_id: Option<String>,
    #[serde(default)]
    pub(crate) directory: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<SessionModel>,
    #[serde(default)]
    pub(crate) time: SessionTime,
}

impl Session {
    pub(crate) fn title(&self) -> Option<String> {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
    }

    /// Whether the session was archived through `PATCH /session/:id`.
    pub(crate) fn is_archived(&self) -> bool {
        self.time.archived.is_some()
    }

    pub(crate) fn model_ref(&self) -> Option<ModelRef> {
        let model = self.model.as_ref()?;
        Some(ModelRef {
            provider_id: model.provider_id.clone()?,
            model_id: model.id.clone(),
        })
    }

    pub(crate) fn variant(&self) -> Option<String> {
        self.model
            .as_ref()
            .and_then(|model| model.variant.clone())
            .filter(|variant| !variant.trim().is_empty())
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct SessionModel {
    pub(crate) id: String,
    #[serde(default, rename = "providerID")]
    pub(crate) provider_id: Option<String>,
    #[serde(default)]
    pub(crate) variant: Option<String>,
}

/// Session timestamps, in milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub(crate) struct SessionTime {
    #[serde(default)]
    pub(crate) updated: Option<u64>,
    #[serde(default)]
    pub(crate) archived: Option<f64>,
}

/// The provider-qualified identity of a model, formatted as `provider/model`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ModelRef {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
}

impl ModelRef {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let (provider_id, model_id) = value.split_once('/')?;
        let provider_id = provider_id.trim();
        let model_id = model_id.trim();
        if provider_id.is_empty() || model_id.is_empty() {
            return None;
        }
        Some(Self {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        })
    }

    pub(crate) fn to_id(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }

    /// The `model` field of a prompt payload.
    pub(crate) fn to_prompt_json(&self) -> Value {
        serde_json::json!({
            "providerID": self.provider_id,
            "modelID": self.model_id,
        })
    }

    /// The `model` field of a session-creation payload, which spells the model id differently.
    pub(crate) fn to_session_json(&self, variant: Option<&str>) -> Value {
        let mut model = serde_json::Map::new();
        model.insert("id".to_owned(), Value::String(self.model_id.clone()));
        model.insert(
            "providerID".to_owned(),
            Value::String(self.provider_id.clone()),
        );
        if let Some(variant) = variant.map(str::trim).filter(|variant| !variant.is_empty()) {
            model.insert("variant".to_owned(), Value::String(variant.to_owned()));
        }
        Value::Object(model)
    }
}

impl std::fmt::Display for ModelRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.to_id())
    }
}

/// One message together with its parts, as `GET /session/:id/message` returns them.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct MessageWithParts {
    pub(crate) info: MessageInfo,
    #[serde(default)]
    pub(crate) parts: Vec<Part>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct MessageInfo {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) role: String,
}

impl MessageInfo {
    pub(crate) fn is_user(&self) -> bool {
        self.role == "user"
    }

    pub(crate) fn is_assistant(&self) -> bool {
        self.role == "assistant"
    }
}

/// A message part, tagged by its `type`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Part {
    #[serde(rename = "text")]
    Text {
        #[serde(default)]
        id: String,
        #[serde(default, rename = "messageID")]
        message_id: String,
        #[serde(default)]
        text: String,
        /// Whether the server, not the model, produced this text.
        #[serde(default)]
        synthetic: Option<bool>,
        #[serde(default)]
        ignored: Option<bool>,
    },
    #[serde(rename = "reasoning")]
    Reasoning {
        #[serde(default)]
        id: String,
        #[serde(default, rename = "messageID")]
        message_id: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        time: Option<PartTime>,
    },
    #[serde(rename = "file")]
    File {
        #[serde(default)]
        id: String,
        #[serde(default)]
        mime: String,
        #[serde(default)]
        url: String,
    },
    #[serde(rename = "tool")]
    Tool {
        #[serde(default)]
        id: String,
        #[serde(default, rename = "messageID")]
        message_id: String,
        #[serde(default, rename = "callID")]
        call_id: String,
        #[serde(default)]
        tool: String,
        state: ToolState,
        #[serde(default)]
        metadata: Option<Value>,
    },
    #[serde(rename = "step-start")]
    StepStart {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "step-finish")]
    StepFinish {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "patch")]
    Patch {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "compaction")]
    Compaction {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "snapshot")]
    Snapshot {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "agent")]
    Agent {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "retry")]
    Retry {
        #[serde(default)]
        id: String,
    },
    #[serde(rename = "subtask")]
    Subtask {
        #[serde(default)]
        id: String,
    },
    #[serde(other)]
    Unknown,
}

impl Part {
    /// The part identifier, which t2code uses as the transcript item id.
    pub(crate) fn id(&self) -> Option<&str> {
        let id = match self {
            Self::Text { id, .. }
            | Self::Reasoning { id, .. }
            | Self::File { id, .. }
            | Self::Tool { id, .. }
            | Self::StepStart { id }
            | Self::StepFinish { id }
            | Self::Patch { id }
            | Self::Compaction { id }
            | Self::Snapshot { id }
            | Self::Agent { id }
            | Self::Retry { id }
            | Self::Subtask { id } => id,
            Self::Unknown => return None,
        };
        (!id.is_empty()).then_some(id.as_str())
    }

    /// The message this part belongs to.
    pub(crate) fn message_id(&self) -> Option<&str> {
        let message_id = match self {
            Self::Text { message_id, .. }
            | Self::Reasoning { message_id, .. }
            | Self::Tool { message_id, .. } => message_id,
            _ => return None,
        };
        (!message_id.is_empty()).then_some(message_id.as_str())
    }

    /// Whether the part carries text the server injected rather than the model.
    pub(crate) fn is_hidden_text(&self) -> bool {
        match self {
            Self::Text {
                synthetic, ignored, ..
            } => synthetic.unwrap_or(false) || ignored.unwrap_or(false),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub(crate) struct PartTime {
    #[serde(default)]
    pub(crate) end: Option<u64>,
}

/// The state of a tool call part, tagged by `status`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub(crate) enum ToolState {
    Pending {
        #[serde(default)]
        input: Option<Value>,
    },
    Running {
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        metadata: Option<Value>,
    },
    Completed {
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        metadata: Option<Value>,
    },
    Error {
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        metadata: Option<Value>,
    },
    #[serde(other)]
    Unknown,
}

impl ToolState {
    /// The tool input. A pending call reports it as a raw JSON string.
    pub(crate) fn input(&self) -> Option<Value> {
        let input = match self {
            Self::Pending { input }
            | Self::Running { input, .. }
            | Self::Completed { input, .. }
            | Self::Error { input, .. } => input.as_ref(),
            Self::Unknown => None,
        }?;
        Some(match input {
            Value::Object(map) => match map.get("raw") {
                Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
                    .unwrap_or_else(|_| Value::String(raw.clone())),
                _ => input.clone(),
            },
            other => other.clone(),
        })
    }

    pub(crate) fn title(&self) -> Option<&str> {
        match self {
            Self::Running { title, .. } | Self::Completed { title, .. } => title.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn metadata(&self) -> Option<&Value> {
        match self {
            Self::Running { metadata, .. }
            | Self::Completed { metadata, .. }
            | Self::Error { metadata, .. } => metadata.as_ref(),
            Self::Pending { .. } | Self::Unknown => None,
        }
    }

    pub(crate) fn output(&self) -> Option<String> {
        match self {
            Self::Completed { output, .. } => output.clone(),
            Self::Error { error, .. } => error.clone(),
            _ => None,
        }
    }
}

/// A pending permission request.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Permission {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) permission: String,
    #[serde(default)]
    pub(crate) patterns: Vec<String>,
    #[serde(default)]
    pub(crate) metadata: Value,
}

/// A pending question request.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct QuestionRequest {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) questions: Vec<Question>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Question {
    #[serde(default)]
    pub(crate) question: String,
    #[serde(default)]
    pub(crate) header: String,
    #[serde(default)]
    pub(crate) options: Vec<QuestionOption>,
    #[serde(default)]
    pub(crate) multiple: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct QuestionOption {
    #[serde(default)]
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) description: String,
}

/// The `GET /config/providers` payload.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct ProviderCatalog {
    #[serde(default)]
    pub(crate) providers: Vec<Provider>,
    /// Provider id to default model id.
    #[serde(default)]
    pub(crate) default: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Provider {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) models: BTreeMap<String, Model>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Model {
    #[serde(default)]
    pub(crate) name: String,
    /// Reasoning variants the model offers, keyed by variant name.
    #[serde(default)]
    pub(crate) variants: BTreeMap<String, Value>,
}

/// One server-sent event. Unknown types are kept and ignored by the caller.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Event {
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) properties: Value,
}

impl Event {
    pub(crate) fn session_id(&self) -> Option<&str> {
        self.properties.get("sessionID")?.as_str()
    }

    /// Looks up a `field/nested` path inside the event payload.
    pub(crate) fn pointer(&self, path: &str) -> Option<&Value> {
        if path.is_empty() {
            return Some(&self.properties);
        }
        path.split('/')
            .try_fold(&self.properties, |value, field| value.get(field))
    }

    pub(crate) fn string(&self, pointer: &str) -> Option<&str> {
        self.pointer(pointer)?.as_str()
    }

    /// Deserializes the event payload itself.
    pub(crate) fn payload<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_value(self.properties.clone()).ok()
    }

    /// Deserializes one field of the event payload.
    pub(crate) fn field<T: serde::de::DeserializeOwned>(&self, field: &str) -> Option<T> {
        serde_json::from_value(self.pointer(field)?.clone()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_parts_by_type_and_keeps_unknown_ones() {
        let parts: Vec<Part> = serde_json::from_value(serde_json::json!([
            {"id": "prt_1", "type": "text", "text": "hello", "time": {"start": 1}},
            {"id": "prt_2", "type": "reasoning", "text": "thinking", "time": {"start": 1, "end": 2}},
            {"id": "prt_3", "type": "tool", "callID": "call_1", "tool": "bash",
             "state": {"status": "completed", "input": {"command": "ls"}, "output": "a\n", "title": "ls",
                       "metadata": {"exit": 0}, "time": {"start": 1, "end": 2}}},
            {"id": "prt_4", "type": "future-part", "whatever": true}
        ]))
        .unwrap();

        assert_eq!(parts[0].id(), Some("prt_1"));
        assert!(matches!(parts[0], Part::Text { ref text, .. } if text == "hello"));
        assert!(matches!(parts[1], Part::Reasoning { ref text, .. } if text == "thinking"));
        let Part::Tool { tool, state, .. } = &parts[2] else {
            panic!("expected a tool part");
        };
        assert_eq!(tool, "bash");
        assert_eq!(state.title(), Some("ls"));
        assert_eq!(state.input().unwrap()["command"], "ls");
        assert_eq!(state.output().as_deref(), Some("a\n"));
        assert!(matches!(parts[3], Part::Unknown));
    }

    #[test]
    fn reads_tool_input_from_a_pending_raw_string() {
        let state: ToolState = serde_json::from_value(serde_json::json!({
            "status": "pending",
            "input": {"raw": "{\"filePath\":\"src/lib.rs\"}"}
        }))
        .unwrap();
        assert_eq!(state.input().unwrap()["filePath"], "src/lib.rs");

        let state: ToolState = serde_json::from_value(
            serde_json::json!({"status": "pending", "input": {"raw": "not json"}}),
        )
        .unwrap();
        assert_eq!(state.input().unwrap(), Value::String("not json".to_owned()));
    }

    #[test]
    fn round_trips_model_ids_and_ignores_unqualified_ones() {
        let model = ModelRef::parse("anthropic/claude-sonnet-4").unwrap();
        assert_eq!(model.to_id(), "anthropic/claude-sonnet-4");
        assert_eq!(
            model.to_prompt_json(),
            serde_json::json!({"providerID": "anthropic", "modelID": "claude-sonnet-4"})
        );
        assert_eq!(
            model.to_session_json(Some("high")),
            serde_json::json!({"id": "claude-sonnet-4", "providerID": "anthropic", "variant": "high"})
        );
        assert_eq!(ModelRef::parse("no-slash"), None);
        assert_eq!(ModelRef::parse("/model"), None);
    }

    #[test]
    fn treats_archived_and_child_sessions_as_not_listable() {
        let archived: Session = serde_json::from_value(serde_json::json!({
            "id": "ses_1", "title": "Old", "time": {"created": 1, "updated": 2, "archived": 3.0}
        }))
        .unwrap();
        assert!(archived.is_archived());
        assert_eq!(archived.title().as_deref(), Some("Old"));

        let child: Session = serde_json::from_value(serde_json::json!({
            "id": "ses_2", "parentID": "ses_1", "title": "   ", "time": {"created": 1, "updated": 2}
        }))
        .unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("ses_1"));
        assert_eq!(child.title(), None);
        assert!(!child.is_archived());
    }

    #[test]
    fn reads_event_fields_and_payloads() {
        let event: Event = serde_json::from_value(serde_json::json!({
            "type": "session.status",
            "properties": {"sessionID": "ses_1", "status": {"type": "retry", "message": "rate limited"}}
        }))
        .unwrap();
        assert_eq!(event.session_id(), Some("ses_1"));
        assert_eq!(event.string("status/type"), Some("retry"));
        assert_eq!(event.string("status/message"), Some("rate limited"));
        assert!(event.string("status/missing").is_none());

        let permission: Permission = serde_json::from_value(serde_json::json!({
            "id": "per_1", "sessionID": "ses_1", "permission": "bash", "patterns": ["ls"], "always": []
        }))
        .unwrap();
        assert_eq!(permission.id, "per_1");
        assert_eq!(permission.patterns, ["ls"]);
    }
}
