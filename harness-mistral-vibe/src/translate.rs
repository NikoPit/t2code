//! Maps Vibe app-server payloads into the events `t2code` renders.
//!
//! The transcript is a list of history entries: messages, reasoning blocks, tool *effects*,
//! callbacks and notices. Each entry update arrives as a JSON patch against the previous one,
//! so an effect that starts as one command and finishes with its output becomes one activity
//! that is replaced in place.

use std::collections::BTreeMap;

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ElicitationAction, ElicitationCustomAnswer,
    ElicitationField, ElicitationFieldKind, ElicitationForm, ElicitationMode, ElicitationOption,
    ElicitationRequest, ElicitationValue, FileChange, FileChangeKind, PromptImage, ThreadMessage,
    ThreadMessageContent, TranscriptMessageId,
};

use crate::protocol::{
    ApprovalDetail, CallbackEntry, UserInputDetail, UserQuestion, UserQuestionRequest,
};

/// The extra single-select value that stands for a typed answer in a question's options.
const OTHER_OPTION: &str = "other";

/// The item ID of a file change inside a multi-file effect.
fn file_item_id(entry_id: &str, path: &str) -> TranscriptMessageId {
    format!("{entry_id}:file:{path}").into()
}

fn entry_type(entry: &Value) -> &str {
    entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn generation_status(entry: &Value) -> ActivityStatus {
    match entry
        .get("generationStatus")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "in_progress" => ActivityStatus::Running,
        _ => ActivityStatus::Completed,
    }
}

pub(crate) fn entry_id(entry: &Value) -> Option<&str> {
    entry.get("id").and_then(Value::as_str)
}

/// Joins the text blocks of a message's content.
pub(crate) fn text_of(content: &Value) -> String {
    let Some(blocks) = content.as_array() else {
        return String::new();
    };
    blocks
        .iter()
        .filter_map(|block| match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").and_then(Value::as_str),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Restores the inline images a message carries.
pub(crate) fn images_of(content: &Value) -> Vec<PromptImage> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let attachment = block.get("attachment")?;
            let source = attachment.get("source")?;
            if source.get("kind").and_then(Value::as_str) != Some("inline") {
                return None;
            }
            let data = BASE64_STANDARD.decode(source.get("data")?.as_str()?).ok()?;
            Some(PromptImage {
                mime_type: attachment
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png")
                    .to_owned(),
                data: data.into(),
            })
        })
        .collect()
}

/// Builds the `message` a prompt or steer carries.
pub(crate) fn content_blocks(prompt: &str, images: &[PromptImage]) -> Value {
    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !prompt.is_empty() || images.is_empty() {
        blocks.push(json!({ "type": "text", "text": prompt }));
    }
    for (index, image) in images.iter().enumerate() {
        let subtype = image
            .mime_type
            .split_once('/')
            .map(|(_, subtype)| subtype)
            .unwrap_or("png");
        blocks.push(json!({
            "type": "image",
            "attachment": {
                "source": {
                    "kind": "inline",
                    "data": BASE64_STANDARD.encode(image.data.as_ref()),
                },
                "alias": format!("image-{index}.{subtype}"),
                "mimeType": image.mime_type,
            },
        }));
    }
    Value::Array(blocks)
}

/// The complete assistant text of a message entry, or `None` for anything else.
pub(crate) fn assistant_text(entry: &Value) -> Option<String> {
    if entry_type(entry) != "message"
        || entry.get("role").and_then(Value::as_str) != Some("assistant")
    {
        return None;
    }
    Some(text_of(&entry["content"]))
}

/// A reasoning entry's thinking activity.
pub(crate) fn reasoning_activity(entry: &Value) -> Option<AgentActivity> {
    if entry_type(entry) != "reasoning" {
        return None;
    }
    let text = entry
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if text.trim().is_empty() {
        return None;
    }
    Some(AgentActivity {
        status: Some(generation_status(entry)),
        kind: AgentActivityKind::Thinking {
            text: text.to_owned(),
        },
    })
}

fn effect_status(entry: &Value) -> Option<ActivityStatus> {
    let status = entry
        .get("state")
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match status {
        "pending" => None,
        "running" | "blocked" => Some(ActivityStatus::Running),
        "completed" => Some(ActivityStatus::Completed),
        "failed" => Some(ActivityStatus::Failed),
        "cancelled" => Some(ActivityStatus::Cancelled),
        "skipped" => Some(ActivityStatus::Denied),
        _ => None,
    }
}

fn effect_output_text(entry: &Value) -> Option<String> {
    entry
        .get("state")
        .and_then(|state| state.get("outputText"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

/// A shell effect's captured transcript, which is what the TUI shows under the command.
fn shell_output(entry: &Value) -> Option<String> {
    let output = entry.get("state")?.get("output")?;
    let field = |name: &str| output.get(name).and_then(Value::as_str).unwrap_or_default();
    let transcript = field("output");
    if !transcript.is_empty() {
        return Some(transcript.to_owned());
    }
    let stdout = field("stdout");
    let stderr = field("stderr");
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => None,
        (false, true) => Some(stdout.to_owned()),
        (true, false) => Some(stderr.to_owned()),
        (false, false) if stdout.ends_with('\n') => Some(format!("{stdout}{stderr}")),
        (false, false) => Some(format!("{stdout}\n{stderr}")),
    }
}

fn format_diff(old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .iter_all_changes()
        .filter_map(|change| {
            let sign = match change.tag() {
                similar::ChangeTag::Delete => '-',
                similar::ChangeTag::Insert => '+',
                similar::ChangeTag::Equal => return None,
            };
            let line = change.value().trim_end_matches(['\r', '\n']);
            Some(format!("{sign}{line}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn change_kind(old: &str, new: &str) -> FileChangeKind {
    if old.is_empty() {
        FileChangeKind::Added
    } else if new.is_empty() {
        FileChangeKind::Deleted
    } else {
        FileChangeKind::Modified
    }
}

fn file_change(path: &str, old: &str, new: &str, status: Option<ActivityStatus>) -> AgentActivity {
    AgentActivity {
        status,
        kind: AgentActivityKind::FileChange {
            change: FileChange {
                path: path.to_owned(),
                kind: change_kind(old, new),
                diff: format_diff(old, new),
            },
        },
    }
}

fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// The file edits an effect reports, as one activity per file where the shape says so.
fn file_changes(
    entry: &Value,
    detail: &Value,
    status: Option<ActivityStatus>,
) -> Vec<(TranscriptMessageId, AgentActivity)> {
    let Some(entry_id) = entry_id(entry) else {
        return Vec::new();
    };
    let input = &detail["input"];
    let Some(path) = input.get("filePath").and_then(Value::as_str).or_else(|| {
        entry
            .get("state")?
            .get("output")?
            .get("file")
            .and_then(Value::as_str)
    }) else {
        return Vec::new();
    };

    if let Some(changes) = input.get("changes").and_then(Value::as_array) {
        // One batch edit of one file: a single change card holding every replacement.
        let diff = changes
            .iter()
            .map(|change| format_diff(field(change, "oldString"), field(change, "newString")))
            .collect::<Vec<_>>()
            .join("\n");
        return vec![(
            file_item_id(entry_id, path),
            AgentActivity {
                status,
                kind: AgentActivityKind::FileChange {
                    change: FileChange {
                        path: path.to_owned(),
                        kind: FileChangeKind::Modified,
                        diff,
                    },
                },
            },
        )];
    }

    let old = if input.get("oldString").is_some() {
        field(input, "oldString").to_owned()
    } else {
        field(&entry["state"]["output"], "previousContent").to_owned()
    };
    let new = if input.get("newString").is_some() {
        field(input, "newString").to_owned()
    } else {
        field(input, "content").to_owned()
    };
    vec![(
        file_item_id(entry_id, path),
        file_change(path, &old, &new, status),
    )]
}

/// The activities one history entry renders as. Effects can render as several.
pub(crate) fn entry_activities(entry: &Value) -> Vec<(TranscriptMessageId, AgentActivity)> {
    let Some(entry_id) = entry_id(entry) else {
        return Vec::new();
    };
    if entry_type(entry) != "effect" {
        return Vec::new();
    }
    let detail = &entry["detail"];
    let kind = field(detail, "kind");
    let status = effect_status(entry);
    if matches!(kind, "file_edit" | "file_write") {
        let changes = file_changes(entry, detail, status);
        if !changes.is_empty() {
            return changes;
        }
    }

    let tool_name = {
        let name = field(detail, "toolName");
        if name.is_empty() {
            entry.get("title").and_then(Value::as_str).unwrap_or("Tool")
        } else {
            name
        }
    };
    let input = detail.get("input").cloned().unwrap_or(Value::Null);
    let output = effect_output_text(entry);

    let activity = match kind {
        "shell" => AgentActivityKind::CommandExecution {
            command: field(&input, "command").to_owned(),
            display_command: None,
            output: shell_output(entry).or(output),
            exit_code: None,
        },
        "file_read" => AgentActivityKind::Read {
            name: tool_name.to_owned(),
            input,
            output,
        },
        "file_search" | "web_search" => AgentActivityKind::Search {
            name: tool_name.to_owned(),
            input,
            output,
        },
        "web_fetch" => AgentActivityKind::Fetch {
            name: tool_name.to_owned(),
            input,
            output,
        },
        _ => match parse_mcp_tool_name(tool_name) {
            Some((server, tool)) => AgentActivityKind::McpCall {
                server,
                tool,
                input,
                output,
            },
            None => AgentActivityKind::ToolCall {
                name: tool_name.to_owned(),
                input,
                output,
            },
        },
    };

    vec![(
        entry_id.to_owned().into(),
        AgentActivity {
            status,
            kind: activity,
        },
    )]
}

/// Splits an MCP tool name (`mcp__server__tool`) the way the ACP adapter reports them.
fn parse_mcp_tool_name(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

/// The transcript entry a replayed history entry contributes.
pub(crate) fn replay_messages(entry: &Value) -> Vec<ThreadMessage> {
    let Some(entry_id) = entry_id(entry) else {
        return Vec::new();
    };
    match entry_type(entry) {
        "message" => {
            let content = &entry["content"];
            let text = text_of(content);
            let images = images_of(content);
            if text.is_empty() && images.is_empty() {
                return Vec::new();
            }
            let content = match entry.get("role").and_then(Value::as_str) {
                Some("user") => ThreadMessageContent::User { text, images },
                Some("assistant") => ThreadMessageContent::Assistant { text },
                _ => return Vec::new(),
            };
            vec![ThreadMessage {
                id: entry_id.to_owned().into(),
                content,
            }]
        }
        "reasoning" => reasoning_activity(entry)
            .map(|activity| ThreadMessage {
                id: entry_id.to_owned().into(),
                content: ThreadMessageContent::Activity(activity),
            })
            .into_iter()
            .collect(),
        "effect" => entry_activities(entry)
            .into_iter()
            .map(|(id, activity)| ThreadMessage {
                id,
                content: ThreadMessageContent::Activity(activity),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The prompt an approval callback asks the user to answer.
pub(crate) fn approval_request(
    callback: &CallbackEntry,
) -> Option<t2code_harness::ApprovalRequest> {
    let detail: ApprovalDetail = serde_json::from_value(callback.detail.clone()).ok()?;
    if !detail.choices.iter().any(|choice| choice == "approve")
        && !detail.choices.iter().any(|choice| choice == "deny")
    {
        return None;
    }

    let effect = &detail.effect;
    let kind = field(effect, "kind");
    let mut description = if kind == "shell" {
        let command = field(&effect["input"], "command");
        if command.is_empty() {
            callback.title.clone()
        } else {
            format!("$ {command}")
        }
    } else {
        let summary = field(&effect["display"], "summary");
        if summary.is_empty() {
            callback.title.clone()
        } else {
            summary.to_owned()
        }
    };

    let permissions = detail
        .required_permissions
        .iter()
        .filter(|permission| !permission.label.is_empty())
        .map(|permission| match &permission.path_scope_root {
            Some(root) if !permission.label.contains(root.as_str()) => {
                format!("{}\n{root}", permission.label)
            }
            _ => permission.label.clone(),
        })
        .collect::<Vec<_>>();
    if !permissions.is_empty() {
        description.push_str("\n\n");
        description.push_str(&permissions.join("\n"));
    }
    if let Some(reason) = detail
        .reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
    {
        description.push_str("\n\n");
        description.push_str(reason.trim());
    }

    Some(t2code_harness::ApprovalRequest {
        id: callback.callback_id.clone(),
        description,
    })
}

/// The form a `user_input` callback asks the user to fill in.
///
/// Each Vibe question becomes one field, and a single-select question gets an extra option
/// backed by a text field so the user can type an answer of their own.
pub(crate) fn elicitation_request(callback: &CallbackEntry) -> Option<ElicitationRequest> {
    let detail: UserInputDetail = serde_json::from_value(callback.detail.clone()).ok()?;
    let request = detail.request;
    if request.questions.is_empty() {
        return None;
    }

    let mut fields = Vec::with_capacity(request.questions.len() * 2);
    let mut custom_answers = BTreeMap::new();
    for (index, question) in request.questions.iter().enumerate() {
        let name = format!("question-{index}");
        let title = if question.question.trim().is_empty() {
            question.header.clone()
        } else {
            question.question.clone()
        };
        let description = [question.context.trim(), question.header.trim()]
            .into_iter()
            .find(|part| !part.is_empty())
            .map(str::to_owned);
        let kind = question_kind(question);
        fields.push(ElicitationField {
            name: name.clone(),
            title: Some(title),
            description,
            required: true,
            kind,
        });

        if let (false, true) = (
            question.hide_other,
            matches!(
                question_kind(question),
                ElicitationFieldKind::SingleSelect { .. }
            ),
        ) {
            let custom_name = format!("{name}-other");
            fields.push(ElicitationField {
                name: custom_name.clone(),
                title: Some("Your answer".to_owned()),
                description: None,
                required: false,
                kind: ElicitationFieldKind::Text {
                    default: None,
                    min_length: None,
                    max_length: None,
                    pattern: None,
                    format: None,
                },
            });
            custom_answers.insert(
                name,
                ElicitationCustomAnswer {
                    option_value: OTHER_OPTION.to_owned(),
                    field_name: custom_name,
                },
            );
        }
    }

    let message = request
        .footer_note
        .clone()
        .filter(|note| !note.trim().is_empty())
        .unwrap_or_else(|| request.questions[0].question.clone());

    Some(ElicitationRequest {
        id: callback.callback_id.clone(),
        message,
        blocks_turn: true,
        mode: ElicitationMode::Form(ElicitationForm {
            title: None,
            description: None,
            fields,
            custom_answers,
        }),
    })
}

fn question_kind(question: &UserQuestion) -> ElicitationFieldKind {
    if question.options.is_empty() {
        return ElicitationFieldKind::Text {
            default: None,
            min_length: None,
            max_length: None,
            pattern: None,
            format: None,
        };
    }
    let mut options = question
        .options
        .iter()
        .map(|choice| ElicitationOption {
            value: choice.label.clone(),
            title: if choice.description.trim().is_empty() {
                choice.label.clone()
            } else {
                format!("{} — {}", choice.label, choice.description.trim())
            },
        })
        .collect::<Vec<_>>();
    let recommended = question
        .options
        .iter()
        .find(|choice| choice.recommended)
        .map(|choice| choice.label.clone());
    if question.multi_select {
        return ElicitationFieldKind::MultiSelect {
            options,
            default: recommended.into_iter().collect(),
            min_items: Some(1),
            max_items: None,
        };
    }
    if !question.hide_other {
        options.push(ElicitationOption {
            value: OTHER_OPTION.to_owned(),
            title: "Other".to_owned(),
        });
    }
    ElicitationFieldKind::SingleSelect {
        options,
        default: recommended,
    }
}

/// The decision an approval answer sends back.
pub(crate) fn approval_output(decision: t2code_harness::ApprovalDecision) -> Value {
    let decision = match decision {
        t2code_harness::ApprovalDecision::Allow => "approve",
        t2code_harness::ApprovalDecision::Deny => "deny",
    };
    json!({ "type": "approval", "decision": { "type": decision } })
}

/// The answers a filled-in question form sends back.
pub(crate) fn user_input_output(
    request: &UserQuestionRequest,
    action: &ElicitationAction,
) -> Value {
    let answers = match action {
        ElicitationAction::Accept(values) => request
            .questions
            .iter()
            .enumerate()
            .filter_map(|(index, question)| {
                let name = format!("question-{index}");
                let value = values.get(&name)?;
                let (answer, is_other) = match value {
                    ElicitationValue::String(value) if value == OTHER_OPTION => (
                        values
                            .get(&format!("{name}-other"))
                            .and_then(|custom| match custom {
                                ElicitationValue::String(custom) => Some(custom.clone()),
                                _ => None,
                            })
                            .unwrap_or_default(),
                        true,
                    ),
                    ElicitationValue::String(value) => (value.clone(), false),
                    ElicitationValue::StringArray(values) => (values.join(", "), false),
                    ElicitationValue::Integer(value) => (value.to_string(), false),
                    ElicitationValue::Number(value) => (value.to_string(), false),
                    ElicitationValue::Boolean(value) => (value.to_string(), false),
                };
                Some(json!({
                    "question": question.question,
                    "answer": answer,
                    "isOther": is_other,
                }))
            })
            .collect::<Vec<_>>(),
        ElicitationAction::Decline | ElicitationAction::Cancel => Vec::new(),
    };
    let cancelled = !matches!(action, ElicitationAction::Accept(_));
    json!({
        "type": "user_input",
        "result": { "answers": answers, "cancelled": cancelled },
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use t2code_harness::{ApprovalDecision, ElicitationValue};

    use super::*;

    #[test]
    fn builds_prompt_blocks_with_text_and_inline_images() {
        let blocks = content_blocks(
            "look at this",
            &[PromptImage {
                mime_type: "image/png".to_owned(),
                data: b"image".to_vec().into(),
            }],
        );
        assert_eq!(blocks[0], json!({ "type": "text", "text": "look at this" }));
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["attachment"]["source"]["kind"], "inline");
        assert_eq!(blocks[1]["attachment"]["source"]["data"], "aW1hZ2U=");
        assert_eq!(blocks[1]["attachment"]["mimeType"], "image/png");

        let images_only = content_blocks(
            "",
            &[PromptImage {
                mime_type: "image/jpeg".to_owned(),
                data: b"image".to_vec().into(),
            }],
        );
        assert_eq!(images_only.as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn maps_a_running_shell_effect_to_a_command_activity() {
        let running = json!({
            "id": "effect-1",
            "type": "effect",
            "title": "file_system.bash",
            "detail": {
                "kind": "shell",
                "toolName": "file_system.bash",
                "input": { "command": "cargo test" },
            },
            "state": { "status": "running", "outputText": "compiling" },
        });
        let activities = entry_activities(&running);
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].0.as_str(), "effect-1");
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Running),
                kind: AgentActivityKind::CommandExecution {
                    command: "cargo test".to_owned(),
                    display_command: None,
                    output: Some("compiling".to_owned()),
                    exit_code: None,
                },
            }
        );

        let completed = json!({
            "id": "effect-1",
            "type": "effect",
            "detail": {
                "kind": "shell",
                "toolName": "file_system.bash",
                "input": { "command": "cargo test" },
            },
            "state": {
                "status": "completed",
                "output": { "stdout": "ok\n", "stderr": "warn\n", "output": "" },
                "outputText": "ran",
            },
        });
        let activities = entry_activities(&completed);
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "cargo test".to_owned(),
                    display_command: None,
                    output: Some("ok\nwarn\n".to_owned()),
                    exit_code: None,
                },
            }
        );
    }

    #[test]
    fn maps_file_edits_to_one_change_per_file() {
        let entry = json!({
            "id": "effect-2",
            "type": "effect",
            "detail": {
                "kind": "file_edit",
                "toolName": "file_edit",
                "input": { "filePath": "src/lib.rs", "oldString": "a\nb\n", "newString": "a\nB\n" },
            },
            "state": { "status": "completed" },
        });
        let activities = entry_activities(&entry);
        assert_eq!(activities[0].0.as_str(), "effect-2:file:src/lib.rs");
        assert_eq!(
            activities[0].1,
            AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    change: FileChange {
                        path: "src/lib.rs".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: "-b\n+B".to_owned(),
                    },
                },
            }
        );
    }

    #[test]
    fn maps_a_file_write_without_previous_content_to_an_added_file() {
        let entry = json!({
            "id": "effect-3",
            "type": "effect",
            "detail": {
                "kind": "file_write",
                "toolName": "file_write",
                "input": { "filePath": "notes.md", "content": "hello\n" },
            },
            "state": { "status": "completed", "output": { "fileExisted": false } },
        });
        let activities = entry_activities(&entry);
        assert!(matches!(
            &activities[0].1.kind,
            AgentActivityKind::FileChange { change }
                if change.kind == FileChangeKind::Added && change.diff == "+hello"
        ));
    }

    #[test]
    fn maps_reads_searches_fetches_and_mcp_calls_by_kind() {
        let read = json!({
            "id": "effect-4",
            "type": "effect",
            "detail": {
                "kind": "file_read",
                "toolName": "file_read",
                "input": { "filePath": "Cargo.toml" },
            },
            "state": { "status": "completed", "outputText": "read 20 lines" },
        });
        assert!(matches!(
            &entry_activities(&read)[0].1.kind,
            AgentActivityKind::Read { name, output: Some(output), .. }
                if name == "file_read" && output == "read 20 lines"
        ));

        let fetch = json!({
            "id": "effect-5",
            "type": "effect",
            "detail": { "kind": "web_fetch", "toolName": "web_fetch", "input": { "url": "https://example.com" } },
            "state": { "status": "running" },
        });
        assert!(matches!(
            &entry_activities(&fetch)[0].1.kind,
            AgentActivityKind::Fetch { .. }
        ));

        let mcp = json!({
            "id": "effect-6",
            "type": "effect",
            "detail": { "kind": "tool", "toolName": "mcp__docs__search", "input": { "query": "acp" } },
            "state": { "status": "completed" },
        });
        assert_eq!(
            entry_activities(&mcp)[0].1.kind,
            AgentActivityKind::McpCall {
                server: "docs".to_owned(),
                tool: "search".to_owned(),
                input: json!({ "query": "acp" }),
                output: None,
            }
        );
    }

    #[test]
    fn reads_a_denied_effect_as_denied() {
        let skipped = json!({
            "id": "effect-7",
            "type": "effect",
            "detail": { "kind": "tool", "toolName": "bash", "input": null },
            "state": { "status": "skipped", "reason": "denied" },
        });
        assert_eq!(
            entry_activities(&skipped)[0].1.status,
            Some(ActivityStatus::Denied)
        );
    }

    #[test]
    fn replays_messages_reasoning_and_effects() {
        let user = json!({
            "id": "user-1",
            "type": "message",
            "role": "user",
            "content": [
                { "type": "text", "text": "Check this" },
                {
                    "type": "image",
                    "attachment": {
                        "source": { "kind": "inline", "data": "aW1hZ2U=" },
                        "alias": "image-0.png",
                        "mimeType": "image/png",
                    },
                },
            ],
        });
        let messages = replay_messages(&user);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::User {
                text: "Check this".to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: b"image".to_vec().into(),
                }],
            }
        );

        let reasoning = json!({
            "id": "reasoning-1",
            "type": "reasoning",
            "text": "Look at the diff",
            "generationStatus": "in_progress",
        });
        assert!(matches!(
            &replay_messages(&reasoning)[0].content,
            ThreadMessageContent::Activity(activity)
                if activity.status == Some(ActivityStatus::Running)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Look at the diff")
        ));

        let notice =
            json!({ "id": "notice-1", "type": "notice", "level": "info", "message": "hi" });
        assert!(replay_messages(&notice).is_empty());
    }

    #[test]
    fn formats_an_approval_as_a_command_with_its_scope() {
        let callback: CallbackEntry = serde_json::from_value(json!({
            "callbackId": "approval-1",
            "sessionId": "s-1",
            "title": "Approve file_system.bash",
            "detail": {
                "kind": "approval",
                "effect": {
                    "kind": "shell",
                    "toolName": "file_system.bash",
                    "display": { "summary": "bash: ls .." },
                    "input": { "command": "ls .." },
                },
                "choices": ["approve", "deny"],
                "requiredPermissions": [{
                    "label": "outside workdir",
                    "pathScopeRoot": "/tmp/other",
                }],
            },
            "state": { "status": "open" },
        }))
        .unwrap();

        let request = approval_request(&callback).expect("an approval");
        assert_eq!(request.id, "approval-1");
        assert_eq!(
            request.description,
            "$ ls ..\n\noutside workdir\n/tmp/other"
        );

        assert_eq!(
            approval_output(ApprovalDecision::Allow),
            json!({ "type": "approval", "decision": { "type": "approve" } })
        );
        assert_eq!(
            approval_output(ApprovalDecision::Deny),
            json!({ "type": "approval", "decision": { "type": "deny" } })
        );
    }

    #[test]
    fn skips_an_approval_that_offers_no_binary_choice() {
        let callback: CallbackEntry = serde_json::from_value(json!({
            "callbackId": "approval-2",
            "detail": { "kind": "approval", "effect": {}, "choices": ["cancel_turn"] },
        }))
        .unwrap();
        assert!(approval_request(&callback).is_none());
    }

    #[test]
    fn turns_questions_into_one_field_per_question_with_a_custom_answer() {
        let callback: CallbackEntry = serde_json::from_value(json!({
            "callbackId": "question-1",
            "detail": {
                "kind": "user_input",
                "request": {
                    "questions": [{
                        "question": "Which colour?",
                        "context": "The theme you want",
                        "header": "Theme",
                        "options": [
                            { "label": "Blue", "description": "Calm", "recommended": true },
                            { "label": "Red", "description": "" },
                        ],
                        "multiSelect": false,
                    }],
                },
            },
            "state": { "status": "open" },
        }))
        .unwrap();

        let request = elicitation_request(&callback).expect("a question");
        assert_eq!(request.id, "question-1");
        assert_eq!(request.message, "Which colour?");
        assert!(request.blocks_turn);
        let ElicitationMode::Form(form) = request.mode else {
            panic!("expected a form");
        };
        assert_eq!(form.fields.len(), 2);
        assert_eq!(form.fields[0].name, "question-0");
        assert_eq!(form.fields[0].label(), "Which colour?");
        let ElicitationFieldKind::SingleSelect { options, default } = &form.fields[0].kind else {
            panic!("expected a single select");
        };
        assert_eq!(default.as_deref(), Some("Blue"));
        assert_eq!(options.len(), 3);
        assert_eq!(options[2].value, OTHER_OPTION);
        assert_eq!(
            form.custom_answers["question-0"].field_name,
            "question-0-other"
        );
    }

    #[test]
    fn sends_the_typed_answer_of_a_custom_option() {
        let request = UserQuestionRequest {
            footer_note: None,
            questions: vec![UserQuestion {
                question: "Which colour?".to_owned(),
                ..UserQuestion::default()
            }],
        };
        let mut answers = BTreeMap::new();
        answers.insert(
            "question-0".to_owned(),
            ElicitationValue::String(OTHER_OPTION.to_owned()),
        );
        answers.insert(
            "question-0-other".to_owned(),
            ElicitationValue::String("Green".to_owned()),
        );
        assert_eq!(
            user_input_output(&request, &ElicitationAction::Accept(answers)),
            json!({
                "type": "user_input",
                "result": {
                    "answers": [{ "question": "Which colour?", "answer": "Green", "isOther": true }],
                    "cancelled": false,
                },
            })
        );

        assert_eq!(
            user_input_output(&request, &ElicitationAction::Cancel),
            json!({
                "type": "user_input",
                "result": { "answers": [], "cancelled": true },
            })
        );
    }
}
