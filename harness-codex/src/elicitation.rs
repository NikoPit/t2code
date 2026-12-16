//! Mapping of Codex's structured input requests onto `t2code`'s elicitation model.
//!
//! Two server requests ask the user for input: MCP servers ask through
//! `mcpServer/elicitation/request`, and the agent asks through `item/tool/requestUserInput`.
//! Only forms that the protocol actually describes are built; anything else is declined so the
//! server is never left waiting.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use t2code_harness::{
    ElicitationAction, ElicitationField, ElicitationFieldKind, ElicitationForm, ElicitationMode,
    ElicitationOption, ElicitationRequest, ElicitationStringFormat, ElicitationUrl,
    ElicitationValue,
};

use crate::schema::{McpElicitationRequestParams, ToolRequestUserInputParams};

/// Which server request an outstanding elicitation answers, so the reply can be shaped for it.
#[derive(Debug, Clone)]
pub(crate) enum PendingElicitation {
    /// An MCP server form or URL request, answered with an action and optional content.
    Mcp,
    /// An agent `requestUserInput` request, answered with one answer list per question.
    UserInput { question_ids: Vec<String> },
}

/// Builds an elicitation for `mcpServer/elicitation/request`.
///
/// Returns `None` for the modes this harness cannot present, such as OpenAI's device verification
/// flow, which has no form to fill in.
pub(crate) fn from_mcp_request(
    id: String,
    params: &McpElicitationRequestParams,
) -> Option<(ElicitationRequest, PendingElicitation)> {
    let mode = params.rest.get("mode")?.as_str()?;
    let message = params
        .rest
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let server = params.server_name.as_deref().unwrap_or("an MCP server");
    let message = if message.is_empty() {
        format!("{server} needs your input")
    } else {
        message
    };
    let blocks_turn = params.turn_id.is_some();

    let request = match mode {
        "form" | "openai/form" | "openaiForm" => {
            let schema = params.rest.get("requestedSchema")?;
            let form = form_from_schema(schema, &message)?;
            ElicitationRequest {
                id,
                message,
                blocks_turn,
                mode: ElicitationMode::Form(form),
            }
        }
        "url" => {
            let url = params.rest.get("url")?.as_str()?.to_owned();
            let elicitation_id = params
                .rest
                .get("elicitationId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            ElicitationRequest {
                id,
                message,
                blocks_turn,
                mode: ElicitationMode::Url(ElicitationUrl {
                    elicitation_id,
                    url,
                }),
            }
        }
        _ => return None,
    };
    Some((request, PendingElicitation::Mcp))
}

/// Builds an elicitation for the agent's own `requestUserInput` request.
pub(crate) fn from_user_input(
    id: String,
    params: &ToolRequestUserInputParams,
) -> Option<(ElicitationRequest, PendingElicitation)> {
    let mut fields = Vec::with_capacity(params.questions.len());
    for question in &params.questions {
        let kind = match &question.options {
            Some(options) if !options.is_empty() => ElicitationFieldKind::SingleSelect {
                options: options
                    .iter()
                    .map(|option| ElicitationOption {
                        value: option.label.clone(),
                        title: if option.description.is_empty() {
                            option.label.clone()
                        } else {
                            format!("{} — {}", option.label, option.description)
                        },
                    })
                    .collect(),
                default: None,
            },
            _ => ElicitationFieldKind::Text {
                default: None,
                min_length: None,
                max_length: None,
                pattern: None,
                format: None,
            },
        };
        fields.push(ElicitationField {
            name: question.id.clone(),
            title: (!question.header.is_empty()).then(|| question.header.clone()),
            description: (!question.question.is_empty()).then(|| question.question.clone()),
            required: true,
            kind,
        });
    }
    if fields.is_empty() {
        return None;
    }
    let message = params
        .questions
        .first()
        .map(|question| {
            if question.question.is_empty() {
                question.header.clone()
            } else {
                question.question.clone()
            }
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "Codex needs your input".to_owned());
    let question_ids = fields.iter().map(|field| field.name.clone()).collect();
    Some((
        ElicitationRequest {
            id,
            message,
            blocks_turn: params.is_blocking,
            mode: ElicitationMode::Form(ElicitationForm {
                title: None,
                description: None,
                fields,
                custom_answers: BTreeMap::new(),
            }),
        },
        PendingElicitation::UserInput { question_ids },
    ))
}

/// Shapes the response for the server request an answer belongs to.
pub(crate) fn reply(kind: &PendingElicitation, action: ElicitationAction) -> Value {
    match kind {
        PendingElicitation::Mcp => {
            let (action, content) = match action {
                ElicitationAction::Accept(answers) => {
                    ("accept", Value::Object(answers_json(answers)))
                }
                ElicitationAction::Decline => ("decline", Value::Null),
                ElicitationAction::Cancel => ("cancel", Value::Null),
            };
            json!({ "action": action, "content": content, "_meta": Value::Null })
        }
        PendingElicitation::UserInput { question_ids } => {
            let mut answers = serde_json::Map::new();
            if let ElicitationAction::Accept(values) = action {
                for question_id in question_ids {
                    let Some(value) = values.get(question_id) else {
                        continue;
                    };
                    let list = match value {
                        ElicitationValue::String(text) if !text.trim().is_empty() => {
                            vec![Value::String(text.trim().to_owned())]
                        }
                        ElicitationValue::StringArray(items) => {
                            items.iter().cloned().map(Value::String).collect()
                        }
                        ElicitationValue::Integer(number) => vec![json!(number.to_string())],
                        ElicitationValue::Number(number) => vec![json!(number.to_string())],
                        ElicitationValue::Boolean(flag) => vec![json!(flag.to_string())],
                        ElicitationValue::String(_) => Vec::new(),
                    };
                    if list.is_empty() {
                        continue;
                    }
                    answers.insert(question_id.clone(), json!({ "answers": list }));
                }
            }
            json!({ "answers": Value::Object(answers) })
        }
    }
}

fn answers_json(answers: BTreeMap<String, ElicitationValue>) -> serde_json::Map<String, Value> {
    answers
        .into_iter()
        .map(|(name, value)| {
            let value = match value {
                ElicitationValue::String(text) => Value::String(text),
                ElicitationValue::Integer(number) => json!(number),
                ElicitationValue::Number(number) => json!(number),
                ElicitationValue::Boolean(flag) => json!(flag),
                ElicitationValue::StringArray(items) => {
                    Value::Array(items.into_iter().map(Value::String).collect())
                }
            };
            (name, value)
        })
        .collect()
}

fn form_from_schema(schema: &Value, _message: &str) -> Option<ElicitationForm> {
    let properties = schema.get("properties")?.as_object()?;
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut fields = Vec::with_capacity(properties.len());
    for (name, property) in properties {
        let Some(kind) = field_kind(property) else {
            continue;
        };
        fields.push(ElicitationField {
            name: name.clone(),
            title: text_field(property, "title"),
            description: text_field(property, "description"),
            required: required.iter().any(|item| item == name),
            kind,
        });
    }
    if fields.is_empty() {
        return None;
    }
    Some(ElicitationForm {
        title: None,
        description: None,
        fields,
        custom_answers: BTreeMap::new(),
    })
}

fn field_kind(property: &Value) -> Option<ElicitationFieldKind> {
    match property.get("type")?.as_str()? {
        "string" => {
            if let Some(options) = select_options(property) {
                return Some(ElicitationFieldKind::SingleSelect {
                    options,
                    default: text_field(property, "default"),
                });
            }
            Some(ElicitationFieldKind::Text {
                default: text_field(property, "default"),
                min_length: number_field(property, "minLength").map(|value| value as u32),
                max_length: number_field(property, "maxLength").map(|value| value as u32),
                pattern: text_field(property, "pattern"),
                format: string_format(property),
            })
        }
        "integer" => Some(ElicitationFieldKind::Integer {
            default: number_field(property, "default").map(|value| value as i64),
            minimum: number_field(property, "minimum").map(|value| value as i64),
            maximum: number_field(property, "maximum").map(|value| value as i64),
        }),
        "number" => Some(ElicitationFieldKind::Number {
            default: number_field(property, "default"),
            minimum: number_field(property, "minimum"),
            maximum: number_field(property, "maximum"),
        }),
        "boolean" => Some(ElicitationFieldKind::Boolean {
            default: property.get("default").and_then(Value::as_bool),
        }),
        "array" => {
            let items = property.get("items")?;
            let options = select_options(items)?;
            let default = property
                .get("default")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Some(ElicitationFieldKind::MultiSelect {
                options,
                default,
                min_items: number_field(property, "minItems").map(|value| value as u64),
                max_items: number_field(property, "maxItems").map(|value| value as u64),
            })
        }
        _ => None,
    }
}

/// Reads a single-choice option list from the three shapes the schema allows.
fn select_options(schema: &Value) -> Option<Vec<ElicitationOption>> {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let options = values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| ElicitationOption {
                value: value.to_owned(),
                title: value.to_owned(),
            })
            .collect::<Vec<_>>();
        return (!options.is_empty()).then_some(options);
    }
    for key in ["oneOf", "anyOf"] {
        let Some(entries) = schema.get(key).and_then(Value::as_array) else {
            continue;
        };
        let options = entries
            .iter()
            .filter_map(|entry| {
                let value = entry
                    .get("const")
                    .or_else(|| entry.get("enum").and_then(|values| values.get(0)))
                    .and_then(Value::as_str)?;
                Some(ElicitationOption {
                    value: value.to_owned(),
                    title: text_field(entry, "title").unwrap_or_else(|| value.to_owned()),
                })
            })
            .collect::<Vec<_>>();
        if !options.is_empty() {
            return Some(options);
        }
    }
    None
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn number_field(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn string_format(property: &Value) -> Option<ElicitationStringFormat> {
    match property.get("format")?.as_str()? {
        "email" => Some(ElicitationStringFormat::Email),
        "uri" => Some(ElicitationStringFormat::Uri),
        "date" => Some(ElicitationStringFormat::Date),
        "date-time" => Some(ElicitationStringFormat::DateTime),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::McpElicitationRequestParams;

    fn mcp_params(value: Value) -> McpElicitationRequestParams {
        serde_json::from_value(value).expect("params parse")
    }

    #[test]
    fn maps_an_mcp_form_to_typed_fields() {
        let params = mcp_params(json!({
            "threadId": "t-1",
            "turnId": "turn-1",
            "serverName": "docs",
            "mode": "form",
            "message": "Which environment?",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "environment": {
                        "type": "string",
                        "title": "Environment",
                        "enum": ["staging", "production"],
                        "default": "staging",
                    },
                    "note": {"type": "string", "minLength": 1},
                    "replicas": {"type": "integer", "minimum": 1, "maximum": 9},
                    "confirm": {"type": "boolean", "default": true},
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "enum": ["a", "b"]},
                    },
                },
                "required": ["environment"],
            },
        }));

        let (request, kind) = from_mcp_request("7".to_owned(), &params).expect("form maps");
        assert_eq!(request.message, "Which environment?");
        assert!(request.blocks_turn);
        assert!(matches!(kind, PendingElicitation::Mcp));
        let ElicitationMode::Form(form) = &request.mode else {
            panic!("expected a form");
        };
        assert_eq!(form.fields.len(), 5);
        let confirm = form
            .fields
            .iter()
            .find(|field| field.name == "confirm")
            .expect("confirm field");
        assert_eq!(
            confirm.kind,
            ElicitationFieldKind::Boolean {
                default: Some(true)
            }
        );
        let environment = form
            .fields
            .iter()
            .find(|field| field.name == "environment")
            .expect("environment field");
        assert!(environment.required);
        assert_eq!(environment.title.as_deref(), Some("Environment"));
        assert_eq!(
            environment.kind,
            ElicitationFieldKind::SingleSelect {
                options: vec![
                    ElicitationOption {
                        value: "staging".to_owned(),
                        title: "staging".to_owned(),
                    },
                    ElicitationOption {
                        value: "production".to_owned(),
                        title: "production".to_owned(),
                    },
                ],
                default: Some("staging".to_owned()),
            }
        );
        let replicas = form
            .fields
            .iter()
            .find(|field| field.name == "replicas")
            .expect("replicas field");
        assert_eq!(
            replicas.kind,
            ElicitationFieldKind::Integer {
                default: None,
                minimum: Some(1),
                maximum: Some(9),
            }
        );
    }

    #[test]
    fn maps_an_mcp_url_mode() {
        let params = mcp_params(json!({
            "threadId": "t-1",
            "turnId": null,
            "serverName": "github",
            "mode": "url",
            "message": "Authorize in your browser",
            "url": "https://example.com/authorize",
            "elicitationId": "elicit-1",
        }));
        let (request, _) = from_mcp_request("3".to_owned(), &params).expect("url maps");
        assert!(!request.blocks_turn);
        assert_eq!(
            request.mode,
            ElicitationMode::Url(ElicitationUrl {
                elicitation_id: "elicit-1".to_owned(),
                url: "https://example.com/authorize".to_owned(),
            })
        );
    }

    #[test]
    fn declines_modes_without_a_presentable_form() {
        let params = mcp_params(json!({
            "threadId": "t-1",
            "turnId": null,
            "serverName": "openai",
            "mode": "openai/userVerification",
            "title": "Verify",
            "description": "",
            "challenge": "123456",
        }));
        assert!(from_mcp_request("1".to_owned(), &params).is_none());
    }

    #[test]
    fn maps_request_user_input_questions() {
        let params: ToolRequestUserInputParams = serde_json::from_value(json!({
            "threadId": "t-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "isBlocking": true,
            "questions": [
                {
                    "id": "approach",
                    "header": "Approach",
                    "question": "Which approach?",
                    "isOther": true,
                    "isSecret": false,
                    "options": [
                        {"label": "Fast", "description": "Ship now"},
                        {"label": "Safe", "description": ""},
                    ],
                },
                {
                    "id": "note",
                    "header": "Note",
                    "question": "Anything else?",
                    "isOther": true,
                    "isSecret": false,
                    "options": null,
                },
            ],
        }))
        .expect("params parse");

        let (request, kind) = from_user_input("9".to_owned(), &params).expect("questions map");
        assert_eq!(request.message, "Which approach?");
        assert!(request.blocks_turn);
        let ElicitationMode::Form(form) = &request.mode else {
            panic!("expected a form");
        };
        assert_eq!(form.fields.len(), 2);
        assert_eq!(
            form.fields[0].kind,
            ElicitationFieldKind::SingleSelect {
                options: vec![
                    ElicitationOption {
                        value: "Fast".to_owned(),
                        title: "Fast — Ship now".to_owned(),
                    },
                    ElicitationOption {
                        value: "Safe".to_owned(),
                        title: "Safe".to_owned(),
                    },
                ],
                default: None,
            }
        );
        assert!(matches!(
            form.fields[1].kind,
            ElicitationFieldKind::Text { .. }
        ));
        assert!(matches!(
            kind,
            PendingElicitation::UserInput { question_ids } if question_ids == ["approach", "note"]
        ));
    }

    #[test]
    fn shapes_replies_for_each_request_kind() {
        let mut answers = BTreeMap::new();
        answers.insert(
            "environment".to_owned(),
            ElicitationValue::String("staging".to_owned()),
        );
        assert_eq!(
            reply(&PendingElicitation::Mcp, ElicitationAction::Accept(answers)),
            json!({
                "action": "accept",
                "content": {"environment": "staging"},
                "_meta": Value::Null,
            })
        );
        assert_eq!(
            reply(&PendingElicitation::Mcp, ElicitationAction::Decline),
            json!({"action": "decline", "content": Value::Null, "_meta": Value::Null})
        );

        let mut answers = BTreeMap::new();
        answers.insert(
            "approach".to_owned(),
            ElicitationValue::String(" Fast ".to_owned()),
        );
        answers.insert(
            "note".to_owned(),
            ElicitationValue::StringArray(vec!["one".to_owned(), "two".to_owned()]),
        );
        assert_eq!(
            reply(
                &PendingElicitation::UserInput {
                    question_ids: vec!["approach".to_owned(), "note".to_owned()],
                },
                ElicitationAction::Accept(answers),
            ),
            json!({
                "answers": {
                    "approach": {"answers": ["Fast"]},
                    "note": {"answers": ["one", "two"]},
                }
            })
        );
        assert_eq!(
            reply(
                &PendingElicitation::UserInput {
                    question_ids: vec!["approach".to_owned()],
                },
                ElicitationAction::Decline,
            ),
            json!({"answers": {}})
        );
    }
}
