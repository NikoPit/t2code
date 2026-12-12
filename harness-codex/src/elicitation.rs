use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, ElicitationMode as AcpElicitationMode, ElicitationPropertySchema,
};
use t2code_harness::{
    ElicitationAction, ElicitationCustomAnswer, ElicitationFieldKind, ElicitationMode,
    ElicitationRequest, ElicitationValue, RunEvent,
};
use t2code_harness_acp::ElicitationOptions;

pub(super) fn request_options(
    raw: &CreateElicitationRequest,
    request: &ElicitationRequest,
) -> ElicitationOptions {
    let blocks_turn = raw
        .meta
        .as_ref()
        .and_then(|meta| meta.get("codex"))
        .and_then(|codex| codex.get("delivery"))
        .and_then(|delivery| delivery.as_str())
        != Some("async");

    let (AcpElicitationMode::Form(schema), ElicitationMode::Form(form)) =
        (&raw.mode, &request.mode)
    else {
        return ElicitationOptions {
            blocks_turn,
            custom_answers: Default::default(),
        };
    };
    let custom_answers = schema
        .requested_schema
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
            form.fields.iter().find(|field| {
                field.name == question
                    && matches!(&field.kind,
                ElicitationFieldKind::SingleSelect { options, .. }
                    if options.iter().any(|option| option.value == "None of the above"))
            })?;
            Some((
                question.to_owned(),
                ElicitationCustomAnswer {
                    option_value: "None of the above".to_owned(),
                    field_name: name.clone(),
                },
            ))
        })
        .collect();
    ElicitationOptions {
        blocks_turn,
        custom_answers,
    }
}

pub(super) fn response_events(
    request: &ElicitationRequest,
    action: &ElicitationAction,
) -> Vec<RunEvent> {
    if request.blocks_turn {
        return Vec::new();
    }
    let (ElicitationMode::Form(form), ElicitationAction::Accept(answers)) = (&request.mode, action)
    else {
        return Vec::new();
    };
    let mut events = Vec::new();
    for field in &form.fields {
        if form
            .custom_answers
            .values()
            .any(|custom| custom.field_name == field.name)
        {
            continue;
        }
        let custom_field = form.custom_answers.get(&field.name);
        let mut parts = match answers.get(&field.name) {
            Some(ElicitationValue::String(value))
                if custom_field.is_some_and(|custom| custom.option_value == *value) =>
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
            custom_field.and_then(|custom| answers.get(&custom.field_name))
        {
            parts.push(note.trim().to_owned());
        }
        parts.retain(|part| !part.trim().is_empty());
        if !parts.is_empty() {
            events.push(RunEvent::ElicitationQuestion {
                text: field.label().to_owned(),
            });
            events.push(RunEvent::UserMessage {
                text: parts.join("\n\n"),
            });
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use t2code_harness::{ElicitationField, ElicitationForm, ElicitationOption};

    #[test]
    fn codex_elicitation_metadata_enables_live_events_and_custom_answers() {
        let mut raw: CreateElicitationRequest = serde_json::from_value(json!({
            "sessionId": "session",
            "mode": "form",
            "message": "Choose an editor",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "editor": { "type": "string", "enum": ["VS Code", "None of the above"] },
                    "note": {
                        "type": "string",
                        "_meta": { "codex": { "questionId": "editor", "role": "user_note" } }
                    }
                }
            },
            "_meta": { "codex": { "delivery": "async" } }
        }))
        .unwrap();
        let mut request = ElicitationRequest {
            id: "request".to_owned(),
            message: raw.message.clone(),
            blocks_turn: true,
            mode: ElicitationMode::Form(ElicitationForm {
                title: None,
                description: None,
                fields: vec![ElicitationField {
                    name: "editor".to_owned(),
                    title: Some("Which editor do you use?".to_owned()),
                    description: None,
                    required: false,
                    kind: ElicitationFieldKind::SingleSelect {
                        options: vec![ElicitationOption {
                            value: "None of the above".to_owned(),
                            title: "None of the above".to_owned(),
                        }],
                        default: None,
                    },
                }],
                custom_answers: Default::default(),
            }),
        };
        let options = request_options(&raw, &request);
        assert!(!options.blocks_turn);
        assert_eq!(options.custom_answers["editor"].field_name, "note");
        request.blocks_turn = options.blocks_turn;
        let ElicitationMode::Form(form) = &mut request.mode else {
            panic!("Expected a form request");
        };
        form.custom_answers = options.custom_answers;
        let choice = ElicitationAction::Accept(
            [(
                "editor".to_owned(),
                ElicitationValue::String("VS Code".to_owned()),
            )]
            .into(),
        );
        assert!(matches!(
            response_events(&request, &choice).as_slice(),
            [RunEvent::ElicitationQuestion { text: question }, RunEvent::UserMessage { text: answer }]
                if question == "Which editor do you use?" && answer == "VS Code"
        ));
        let custom = ElicitationAction::Accept(
            [
                (
                    "editor".to_owned(),
                    ElicitationValue::String("None of the above".to_owned()),
                ),
                (
                    "note".to_owned(),
                    ElicitationValue::String("Zed".to_owned()),
                ),
            ]
            .into(),
        );
        assert!(matches!(
            response_events(&request, &custom).as_slice(),
            [RunEvent::ElicitationQuestion { text: question }, RunEvent::UserMessage { text: answer }]
                if question == "Which editor do you use?" && answer == "Zed"
        ));
        assert!(response_events(&request, &ElicitationAction::Decline).is_empty());

        let ElicitationMode::Form(form) = &mut request.mode else {
            unreachable!();
        };
        let mut second = form.fields[0].clone();
        second.name = "editor_backup".to_owned();
        second.title = Some("Backup editor?".to_owned());
        form.fields.push(second);
        let both = ElicitationAction::Accept(
            [
                (
                    "editor".to_owned(),
                    ElicitationValue::String("VS Code".to_owned()),
                ),
                (
                    "editor_backup".to_owned(),
                    ElicitationValue::String("Vim".to_owned()),
                ),
            ]
            .into(),
        );
        assert!(matches!(
            response_events(&request, &both).as_slice(),
            [RunEvent::ElicitationQuestion { text: first }, RunEvent::UserMessage { text: editor },
             RunEvent::ElicitationQuestion { text: second }, RunEvent::UserMessage { text: backup }]
            if first == "Which editor do you use?" && editor == "VS Code"
                && second == "Backup editor?" && backup == "Vim"
        ));

        raw.meta = None;
        let options = request_options(&raw, &request);
        assert!(options.blocks_turn);
        request.blocks_turn = options.blocks_turn;
        assert!(response_events(&request, &choice).is_empty());
    }
}
