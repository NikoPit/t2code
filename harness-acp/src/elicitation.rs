use std::collections::{BTreeMap, HashSet};

use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction as AcpElicitationAction, ElicitationContentValue,
    ElicitationMode as AcpElicitationMode, ElicitationPropertySchema, ElicitationSchema,
    MultiSelectItems, StringFormat,
};
use t2code_harness::{
    ElicitationAction, ElicitationField, ElicitationFieldKind, ElicitationForm, ElicitationMode,
    ElicitationOption, ElicitationRequest, ElicitationStringFormat, ElicitationUrl,
    ElicitationValue,
};

/// Converts an ACP elicitation request into a harness elicitation request.
///
/// Returns `None` when the request uses an unknown mode or unsupported property schema
/// that must not be rendered as a known control.
pub(crate) fn from_acp_request(
    id: String,
    request: &CreateElicitationRequest,
) -> Option<ElicitationRequest> {
    let mode = match &request.mode {
        AcpElicitationMode::Form(form) => {
            ElicitationMode::Form(from_acp_schema(&form.requested_schema)?)
        }
        AcpElicitationMode::Url(url) => ElicitationMode::Url(ElicitationUrl {
            elicitation_id: url.elicitation_id.to_string(),
            url: url.url.clone(),
        }),
        _ => return None,
    };

    Some(ElicitationRequest {
        id,
        message: request.message.clone(),
        // codex-acp tags requests that stay open while the agent keeps working.
        blocks_turn: request
            .meta
            .as_ref()
            .and_then(|meta| meta.get("codex"))
            .and_then(|codex| codex.get("delivery"))
            .and_then(serde_json::Value::as_str)
            != Some("async"),
        mode,
    })
}

/// Mirrors the quoted question and answer that codex-acp includes in history replay.
pub(crate) fn async_reply_text(
    request: &ElicitationRequest,
    action: &ElicitationAction,
) -> Option<String> {
    if request.blocks_turn {
        return None;
    }
    let (ElicitationMode::Form(form), ElicitationAction::Accept(answers)) = (&request.mode, action)
    else {
        return None;
    };
    let mut replies = Vec::new();
    for field in &form.fields {
        if form.custom_answers.values().any(|name| name == &field.name) {
            continue;
        }
        let custom_field = form.custom_answers.get(&field.name);
        let mut parts = match answers.get(&field.name) {
            Some(ElicitationValue::String(value))
                if custom_field.is_some() && value == "None of the above" =>
            {
                Vec::new()
            }
            Some(ElicitationValue::String(value)) => vec![value.trim().to_owned()],
            Some(ElicitationValue::StringArray(values)) => values.clone(),
            Some(ElicitationValue::Integer(value)) => vec![value.to_string()],
            Some(ElicitationValue::Number(value)) => vec![value.to_string()],
            Some(ElicitationValue::Boolean(value)) => vec![value.to_string()],
            None => Vec::new(),
        };
        if let Some(ElicitationValue::String(note)) =
            custom_field.and_then(|name| answers.get(name))
        {
            parts.push(note.trim().to_owned());
        }
        parts.retain(|part| !part.trim().is_empty());
        if !parts.is_empty() {
            let question = field
                .label()
                .chars()
                .take(512)
                .collect::<String>()
                .replace(['\r', '\n'], " ");
            replies.push(format!("> {question}\n\n{}", parts.join("\n\n")));
        }
    }
    (!replies.is_empty()).then(|| replies.join("\n\n"))
}

fn from_acp_schema(schema: &ElicitationSchema) -> Option<ElicitationForm> {
    let required: HashSet<&str> = schema
        .required
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect();

    let mut fields = Vec::with_capacity(schema.properties.len());
    for (name, property) in &schema.properties {
        let is_required = required.contains(name.as_str());
        let field = from_acp_property(name, property, is_required)?;
        fields.push(field);
    }

    let custom_answers = schema
        .properties
        .iter()
        .filter_map(|(name, property)| {
            let ElicitationPropertySchema::String(property) = property else {
                return None;
            };
            let codex = property.meta.as_ref()?.get("codex")?;
            let question = codex.get("questionId")?.as_str()?;
            if codex.get("role")?.as_str()? != "user_note" {
                return None;
            }
            fields.iter().find(|field| {
                field.name == question
                    && matches!(&field.kind,
                ElicitationFieldKind::SingleSelect { options, .. }
                    if options.iter().any(|option| option.value == "None of the above"))
            })?;
            Some((question.to_owned(), name.clone()))
        })
        .collect();

    Some(ElicitationForm {
        custom_answers,

        title: schema.title.clone(),
        description: schema.description.clone(),
        fields,
    })
}

fn from_acp_property(
    name: &str,
    property: &ElicitationPropertySchema,
    required: bool,
) -> Option<ElicitationField> {
    match property {
        ElicitationPropertySchema::String(schema) => {
            let kind = if let Some(options) = schema.one_of.as_ref().filter(|opts| !opts.is_empty())
            {
                ElicitationFieldKind::SingleSelect {
                    options: options
                        .iter()
                        .map(|opt| ElicitationOption {
                            value: opt.value.clone(),
                            title: opt.title.clone(),
                        })
                        .collect(),
                    default: schema.default.clone(),
                }
            } else if let Some(values) = schema
                .enum_values
                .as_ref()
                .filter(|values| !values.is_empty())
            {
                ElicitationFieldKind::SingleSelect {
                    options: values
                        .iter()
                        .map(|value| ElicitationOption {
                            value: value.clone(),
                            title: value.clone(),
                        })
                        .collect(),
                    default: schema.default.clone(),
                }
            } else {
                ElicitationFieldKind::Text {
                    default: schema.default.clone(),
                    min_length: schema.min_length,
                    max_length: schema.max_length,
                    pattern: schema.pattern.clone(),
                    format: schema.format.and_then(from_acp_format),
                }
            };

            Some(ElicitationField {
                name: name.to_owned(),
                title: schema.title.clone(),
                description: schema.description.clone(),
                required,
                kind,
            })
        }
        ElicitationPropertySchema::Array(schema) => {
            let options = match &schema.items {
                MultiSelectItems::String(items) => items
                    .values
                    .iter()
                    .map(|value| ElicitationOption {
                        value: value.clone(),
                        title: value.clone(),
                    })
                    .collect(),
                MultiSelectItems::Titled(items) => items
                    .options
                    .iter()
                    .map(|opt| ElicitationOption {
                        value: opt.value.clone(),
                        title: opt.title.clone(),
                    })
                    .collect(),
                _ => return None,
            };

            Some(ElicitationField {
                name: name.to_owned(),
                title: schema.title.clone(),
                description: schema.description.clone(),
                required,
                kind: ElicitationFieldKind::MultiSelect {
                    options,
                    default: schema.default.clone().unwrap_or_default(),
                    min_items: schema.min_items,
                    max_items: schema.max_items,
                },
            })
        }
        ElicitationPropertySchema::Integer(schema) => Some(ElicitationField {
            name: name.to_owned(),
            title: schema.title.clone(),
            description: schema.description.clone(),
            required,
            kind: ElicitationFieldKind::Integer {
                default: schema.default,
                minimum: schema.minimum,
                maximum: schema.maximum,
            },
        }),
        ElicitationPropertySchema::Number(schema) => Some(ElicitationField {
            name: name.to_owned(),
            title: schema.title.clone(),
            description: schema.description.clone(),
            required,
            kind: ElicitationFieldKind::Number {
                default: schema.default,
                minimum: schema.minimum,
                maximum: schema.maximum,
            },
        }),
        ElicitationPropertySchema::Boolean(schema) => Some(ElicitationField {
            name: name.to_owned(),
            title: schema.title.clone(),
            description: schema.description.clone(),
            required,
            kind: ElicitationFieldKind::Boolean {
                default: schema.default,
            },
        }),
        _ => None,
    }
}

fn from_acp_format(format: StringFormat) -> Option<ElicitationStringFormat> {
    match format {
        StringFormat::Email => Some(ElicitationStringFormat::Email),
        StringFormat::Uri => Some(ElicitationStringFormat::Uri),
        StringFormat::Date => Some(ElicitationStringFormat::Date),
        StringFormat::DateTime => Some(ElicitationStringFormat::DateTime),
        _ => None,
    }
}

/// Converts a harness elicitation action into an ACP response.
pub(crate) fn to_acp_response(
    action: ElicitationAction,
    is_url_mode: bool,
) -> CreateElicitationResponse {
    let acp_action = match action {
        ElicitationAction::Accept(values) => {
            if is_url_mode {
                AcpElicitationAction::Accept(ElicitationAcceptAction::new())
            } else {
                let content = values
                    .into_iter()
                    .map(|(key, value)| (key, to_acp_value(value)))
                    .collect::<BTreeMap<_, _>>();
                AcpElicitationAction::Accept(ElicitationAcceptAction::new().content(content))
            }
        }
        ElicitationAction::Decline => AcpElicitationAction::Decline,
        ElicitationAction::Cancel => AcpElicitationAction::Cancel,
    };
    CreateElicitationResponse::new(acp_action)
}

fn to_acp_value(value: ElicitationValue) -> ElicitationContentValue {
    match value {
        ElicitationValue::String(s) => ElicitationContentValue::String(s),
        ElicitationValue::Integer(n) => ElicitationContentValue::Integer(n),
        ElicitationValue::Number(n) => ElicitationContentValue::Number(n),
        ElicitationValue::Boolean(b) => ElicitationContentValue::Boolean(b),
        ElicitationValue::StringArray(items) => ElicitationContentValue::StringArray(items),
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{
        BooleanPropertySchema, ElicitationFormMode, ElicitationSessionScope, ElicitationUrlMode,
        EnumOption, IntegerPropertySchema, MultiSelectPropertySchema, NumberPropertySchema,
        StringPropertySchema,
    };

    use super::*;

    #[test]
    fn maps_all_form_field_types_and_response_values() {
        let mut schema = ElicitationSchema::new()
            .title("Configure deploy")
            .description("Select target options");
        schema.properties.insert(
            "env".to_owned(),
            ElicitationPropertySchema::String(
                StringPropertySchema::new()
                    .title("Environment")
                    .one_of(vec![
                        EnumOption::new("staging", "Staging"),
                        EnumOption::new("prod", "Production"),
                    ])
                    .default_value("staging"),
            ),
        );
        schema.properties.insert(
            "regions".to_owned(),
            ElicitationPropertySchema::Array(
                MultiSelectPropertySchema::new(vec!["us".to_owned(), "eu".to_owned()])
                    .min_items(1)
                    .max_items(2),
            ),
        );
        schema.properties.insert(
            "replicas".to_owned(),
            ElicitationPropertySchema::Integer(
                IntegerPropertySchema::new()
                    .minimum(1)
                    .maximum(10)
                    .default_value(2),
            ),
        );
        schema.properties.insert(
            "ratio".to_owned(),
            ElicitationPropertySchema::Number(
                NumberPropertySchema::new().minimum(0.0).maximum(1.0),
            ),
        );
        schema.properties.insert(
            "dry_run".to_owned(),
            ElicitationPropertySchema::Boolean(BooleanPropertySchema::new().default_value(true)),
        );
        schema.properties.insert(
            "email".to_owned(),
            ElicitationPropertySchema::String(StringPropertySchema::email().min_length(3)),
        );
        schema.required = Some(vec!["env".to_owned(), "email".to_owned()]);

        let request = CreateElicitationRequest::new(
            ElicitationFormMode::new(ElicitationSessionScope::new("sess-1"), schema),
            "Provide deployment parameters",
        );

        let converted = from_acp_request("1".to_owned(), &request).expect("form converts");
        assert!(converted.blocks_turn);
        let mut async_request = request.clone();
        async_request.meta = Some(
            [(
                "codex".to_owned(),
                serde_json::json!({ "delivery": "async" }),
            )]
            .into_iter()
            .collect(),
        );
        assert!(
            !from_acp_request("async".to_owned(), &async_request)
                .unwrap()
                .blocks_turn
        );
        assert_eq!(converted.id, "1");
        assert_eq!(converted.message, "Provide deployment parameters");
        let ElicitationMode::Form(form) = converted.mode else {
            panic!("expected form mode");
        };
        assert_eq!(form.title.as_deref(), Some("Configure deploy"));
        assert_eq!(form.fields.len(), 6);

        let mut answers = BTreeMap::new();
        answers.insert(
            "env".to_owned(),
            ElicitationValue::String("prod".to_owned()),
        );
        answers.insert(
            "regions".to_owned(),
            ElicitationValue::StringArray(vec!["us".to_owned()]),
        );
        answers.insert("replicas".to_owned(), ElicitationValue::Integer(3));
        answers.insert("ratio".to_owned(), ElicitationValue::Number(0.5));
        answers.insert("dry_run".to_owned(), ElicitationValue::Boolean(false));

        let response = to_acp_response(ElicitationAction::Accept(answers), false);
        let AcpElicitationAction::Accept(accepted) = response.action else {
            panic!("expected accept response");
        };
        let content = accepted.content.expect("form accept has content");
        assert_eq!(
            content.get("env"),
            Some(&ElicitationContentValue::String("prod".to_owned()))
        );
        assert_eq!(
            content.get("replicas"),
            Some(&ElicitationContentValue::Integer(3))
        );
        assert_eq!(
            content.get("dry_run"),
            Some(&ElicitationContentValue::Boolean(false))
        );
    }

    #[test]
    fn maps_url_elicitation_and_omits_content_on_accept() {
        let request = CreateElicitationRequest::new(
            ElicitationUrlMode::new(
                ElicitationSessionScope::new("sess-1"),
                "elicit-42",
                "https://example.com/auth",
            ),
            "Sign in to continue",
        );

        let converted = from_acp_request("2".to_owned(), &request).expect("url converts");
        assert_eq!(
            converted.mode,
            ElicitationMode::Url(ElicitationUrl {
                elicitation_id: "elicit-42".to_owned(),
                url: "https://example.com/auth".to_owned(),
            })
        );

        let response = to_acp_response(ElicitationAction::Accept(BTreeMap::new()), true);
        assert_eq!(
            response.action,
            AcpElicitationAction::Accept(ElicitationAcceptAction::new())
        );
    }
}
