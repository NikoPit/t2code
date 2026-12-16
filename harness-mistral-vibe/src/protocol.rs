//! Typed views of the payloads `vibe-app-server` sends.
//!
//! Parsing is deliberately tolerant: the app server adds fields across releases, and a payload
//! this crate does not understand must not break a live session.

use serde::Deserialize;
use serde_json::Value;

/// The app-server wire protocol this crate speaks.
pub(crate) const PROTOCOL_VERSION: u64 = 1;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Session {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) status: SessionStatus,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) reasoning_effort: Option<String>,
    #[serde(default)]
    pub(crate) context_usage: Option<Usage>,
}

impl Session {
    /// Title as the transcript shows it, trimmed, or `None` when the session has none yet.
    pub(crate) fn name(&self) -> Option<String> {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
    }
}

/// A session's lifecycle state. `kind` is one of `idle`, `running`, `blocked`, `failed` or
/// `archived`; unknown kinds read as idle.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionStatus {
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) active_turn_id: Option<String>,
    #[serde(default)]
    pub(crate) message: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Usage {
    #[serde(default)]
    pub(crate) total_tokens: i64,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Stats {
    #[serde(default)]
    pub(crate) session_prompt_tokens: i64,
    #[serde(default)]
    pub(crate) session_completion_tokens: i64,
    #[serde(default)]
    pub(crate) session_cached_tokens: i64,
    #[serde(default)]
    pub(crate) input_price_per_million: f64,
    #[serde(default)]
    pub(crate) output_price_per_million: f64,
    #[serde(default)]
    pub(crate) cached_input_price_per_million: Option<f64>,
    #[serde(default)]
    pub(crate) context_tokens: i64,
}

impl Stats {
    /// Session cost in dollars, discounting cached prompt tokens as the app server prices them.
    pub(crate) fn cost(&self) -> f64 {
        let cached = self.session_cached_tokens.min(self.session_prompt_tokens) as f64;
        let uncached = self.session_prompt_tokens as f64 - cached;
        let cached_price = self
            .cached_input_price_per_million
            .unwrap_or(self.input_price_per_million);
        let input = uncached * self.input_price_per_million + cached * cached_price;
        let output = self.session_completion_tokens as f64 * self.output_price_per_million;
        (input + output) / 1_000_000.0
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PublicError {
    #[serde(default)]
    pub(crate) message: String,
}

/// One turn of a session. `status` is `in_progress`, `completed`, `failed` or `interrupted`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Turn {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) error: Option<PublicError>,
}

/// The state a session-attaching call answers with.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionState {
    #[serde(default)]
    pub(crate) session: Session,
    #[serde(default)]
    pub(crate) history: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AttachResponse {
    #[serde(default)]
    pub(crate) state: SessionState,
}

/// One project thread as `session/list` reports it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListedSession {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) preview: String,
    #[serde(default)]
    pub(crate) updated_at: i64,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionListResponse {
    #[serde(default)]
    pub(crate) items: Vec<ListedSession>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

/// One model as `config/read` lists it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelConfig {
    #[serde(default)]
    pub(crate) alias: String,
    #[serde(default)]
    pub(crate) display_name: String,
    /// The level this model is configured with now.
    #[serde(default)]
    pub(crate) thinking: String,
    #[serde(default)]
    pub(crate) thinking_levels: Vec<String>,
    /// The model's context window, when the app server knows it.
    #[serde(default)]
    pub(crate) max_context_length: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigView {
    #[serde(default)]
    pub(crate) active_model: Option<ModelConfig>,
    #[serde(default)]
    pub(crate) default_model_alias: String,
    #[serde(default)]
    pub(crate) models: Vec<ModelConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigReadResponse {
    #[serde(default)]
    pub(crate) config: ConfigView,
}

/// A `callback/call` payload: an approval or a question the agent is blocked on.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallbackEntry {
    #[serde(default)]
    pub(crate) callback_id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) detail: Value,
    #[serde(default)]
    pub(crate) state: Value,
}

impl CallbackEntry {
    pub(crate) fn kind(&self) -> &str {
        self.detail
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.state.get("status").and_then(Value::as_str) == Some("open")
    }
}

/// An `approval` callback's `detail`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApprovalDetail {
    #[serde(default)]
    pub(crate) effect: Value,
    #[serde(default)]
    pub(crate) required_permissions: Vec<RequiredPermission>,
    #[serde(default)]
    pub(crate) choices: Vec<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequiredPermission {
    #[serde(default)]
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) path_scope_root: Option<String>,
}

/// A `user_input` callback's `detail`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserInputDetail {
    #[serde(default)]
    pub(crate) request: UserQuestionRequest,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserQuestionRequest {
    #[serde(default)]
    pub(crate) questions: Vec<UserQuestion>,
    #[serde(default)]
    pub(crate) footer_note: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserQuestion {
    #[serde(default)]
    pub(crate) question: String,
    #[serde(default)]
    pub(crate) context: String,
    #[serde(default)]
    pub(crate) header: String,
    #[serde(default)]
    pub(crate) options: Vec<QuestionChoice>,
    #[serde(default)]
    pub(crate) multi_select: bool,
    #[serde(default)]
    pub(crate) hide_other: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuestionChoice {
    #[serde(default)]
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) recommended: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_a_session_state_with_history_and_turns() {
        let response: AttachResponse = serde_json::from_value(json!({
            "lastEventId": 12,
            "state": {
                "eventId": 12,
                "session": {
                    "id": "s-1",
                    "title": "  Fix the flaky test  ",
                    "status": { "type": "blocked", "callbackId": "cb-1" },
                    "updatedAt": 1_700_000_000_000_i64,
                    "model": "mistral-large-4-0",
                    "reasoningEffort": "high",
                    "contextUsage": { "inputTokens": 10, "outputTokens": 2, "totalTokens": 12 },
                },
                "history": [{ "type": "message", "role": "user" }],
                "turns": [{ "id": "turn-1", "status": "in_progress" }],
            },
        }))
        .unwrap();

        assert_eq!(
            response.state.session.name().as_deref(),
            Some("Fix the flaky test")
        );
        assert_eq!(response.state.session.status.kind, "blocked");
        assert_eq!(
            response
                .state
                .session
                .context_usage
                .map(|usage| usage.total_tokens),
            Some(12)
        );
        assert_eq!(response.state.history.unwrap().len(), 1);
    }

    #[test]
    fn prices_a_session_like_the_app_server_does() {
        let stats = Stats {
            session_prompt_tokens: 1_000_000,
            session_completion_tokens: 1_000_000,
            session_cached_tokens: 400_000,
            input_price_per_million: 1.0,
            output_price_per_million: 2.0,
            cached_input_price_per_million: Some(0.25),
            context_tokens: 0,
        };
        assert!((stats.cost() - 2.7).abs() < 1e-9, "{}", stats.cost());
    }

    #[test]
    fn reads_models_and_their_thinking_levels() {
        let response: ConfigReadResponse = serde_json::from_value(json!({
            "config": {
                "activeModel": {
                    "alias": "mistral-large-4-0",
                    "thinking": "high",
                    "thinkingLevels": ["low", "medium", "high"],
                },
                "defaultModelAlias": "mistral-large-4-0",
                "models": [{
                    "name": "Mistral Large 4",
                    "alias": "mistral-large-4-0",
                    "displayName": "Mistral Large 4",
                    "thinking": "low",
                    "thinkingLevels": ["low", "medium", "high"],
                }],
            },
        }))
        .unwrap();

        assert_eq!(response.config.models.len(), 1);
        assert_eq!(response.config.models[0].thinking_levels.len(), 3);
        assert_eq!(
            response.config.active_model.map(|model| model.thinking),
            Some("high".to_owned())
        );
    }
}
