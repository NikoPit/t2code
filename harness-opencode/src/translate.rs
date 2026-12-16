//! Mapping OpenCode parts and events into the transcript entries and activities the TUI renders.
//!
//! The server streams parts as full snapshots (`message.part.updated`) and, for text and reasoning,
//! also as field deltas (`message.part.delta`). Both are handled so a turn renders the same way
//! whichever of the two the server sends: a snapshot that extends the text already emitted becomes
//! a delta, and a snapshot that rewrites it replaces the item.

use std::collections::HashMap;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde_json::Value;
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind, PromptImage,
    RunEvent, ThreadMessage, ThreadMessageContent, TranscriptMessageId,
};

use crate::protocol::{MessageWithParts, Part, Permission, QuestionRequest, ToolState};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Text,
    Reasoning,
    Tool,
}

struct PartText {
    kind: PartKind,
    text: String,
    status: ActivityStatus,
}

/// Tracks the parts of the live turn so snapshots and deltas produce one consistent transcript.
#[derive(Default)]
pub(crate) struct Reducer {
    parts: HashMap<String, PartText>,
}

impl Reducer {
    /// Forgets the previous turn. Part identifiers are unique per session, so this only bounds
    /// memory; it never drops text the user still needs.
    pub(crate) fn begin_turn(&mut self) {
        self.parts.clear();
    }

    /// Applies a full part snapshot and returns the events that render it.
    pub(crate) fn part_updated(&mut self, part: Part) -> Vec<RunEvent> {
        if part.is_hidden_text() {
            return Vec::new();
        }
        let Some(part_id) = part.id().map(str::to_owned) else {
            return Vec::new();
        };
        match part {
            Part::Text { text, .. } => self.text_snapshot(part_id, text),
            Part::Reasoning { text, time, .. } => {
                let status = match time.and_then(|time| time.end) {
                    Some(_) => ActivityStatus::Completed,
                    None => ActivityStatus::Running,
                };
                self.reasoning_snapshot(part_id, text, status)
            }
            Part::Tool {
                call_id,
                tool,
                state,
                metadata,
                ..
            } => {
                let item_id = if part_id.is_empty() { call_id } else { part_id };
                self.parts.insert(
                    item_id.clone(),
                    PartText {
                        kind: PartKind::Tool,
                        text: String::new(),
                        status: tool_status(&state).unwrap_or(ActivityStatus::Running),
                    },
                );
                vec![RunEvent::Activity {
                    item_id: TranscriptMessageId::from(item_id),
                    activity: tool_activity(&tool, &state, metadata.as_ref()),
                }]
            }
            _ => Vec::new(),
        }
    }

    /// Appends a field delta, which the server sends for `text` fields.
    pub(crate) fn part_delta(&mut self, part_id: &str, field: &str, delta: &str) -> Vec<RunEvent> {
        if field != "text" || delta.is_empty() {
            return Vec::new();
        }
        let Some(part) = self.parts.get_mut(part_id) else {
            // Without a snapshot the part type is unknown, and guessing would duplicate text.
            return Vec::new();
        };
        part.text.push_str(delta);
        let item_id = TranscriptMessageId::from(part_id.to_owned());
        match part.kind {
            PartKind::Text => vec![RunEvent::AssistantTextDelta {
                item_id,
                delta: delta.to_owned(),
            }],
            PartKind::Reasoning => vec![RunEvent::Activity {
                item_id,
                activity: thinking(part.text.clone(), ActivityStatus::Running),
            }],
            PartKind::Tool => Vec::new(),
        }
    }

    /// Removes the activity a dropped part represents, if it had one.
    pub(crate) fn part_removed(&mut self, part_id: &str) -> Vec<RunEvent> {
        match self.parts.remove(part_id) {
            Some(part) if part.kind != PartKind::Text => vec![RunEvent::ActivityRemoved {
                item_id: TranscriptMessageId::from(part_id.to_owned()),
            }],
            _ => Vec::new(),
        }
    }

    /// Closes reasoning blocks that were still streaming when the turn ended.
    pub(crate) fn finish_turn(&mut self) -> Vec<RunEvent> {
        let mut events = Vec::new();
        for (part_id, part) in &mut self.parts {
            if part.kind == PartKind::Reasoning && part.status == ActivityStatus::Running {
                part.status = ActivityStatus::Completed;
                events.push(RunEvent::Activity {
                    item_id: TranscriptMessageId::from(part_id.clone()),
                    activity: thinking(part.text.clone(), ActivityStatus::Completed),
                });
            }
        }
        events
    }

    fn text_snapshot(&mut self, part_id: String, text: String) -> Vec<RunEvent> {
        let item_id = TranscriptMessageId::from(part_id.clone());
        let previous = match self.parts.get(&part_id) {
            Some(part) if part.kind == PartKind::Text => part.text.clone(),
            _ => String::new(),
        };
        self.parts.insert(
            part_id,
            PartText {
                kind: PartKind::Text,
                text: text.clone(),
                status: ActivityStatus::Running,
            },
        );
        if text == previous {
            return Vec::new();
        }
        if let Some(delta) = text.strip_prefix(previous.as_str()) {
            if delta.is_empty() {
                return Vec::new();
            }
            return vec![RunEvent::AssistantTextDelta {
                item_id,
                delta: delta.to_owned(),
            }];
        }
        vec![RunEvent::AssistantMessage { item_id, text }]
    }

    fn reasoning_snapshot(
        &mut self,
        part_id: String,
        text: String,
        status: ActivityStatus,
    ) -> Vec<RunEvent> {
        let previous = match self.parts.get(&part_id) {
            Some(part) if part.kind == PartKind::Reasoning => part.text.clone(),
            _ => String::new(),
        };
        self.parts.insert(
            part_id.clone(),
            PartText {
                kind: PartKind::Reasoning,
                text: text.clone(),
                status,
            },
        );
        if text == previous && status == ActivityStatus::Running {
            return Vec::new();
        }
        vec![RunEvent::Activity {
            item_id: TranscriptMessageId::from(part_id),
            activity: thinking(text, status),
        }]
    }
}

fn thinking(text: String, status: ActivityStatus) -> AgentActivity {
    AgentActivity {
        status: Some(status),
        kind: AgentActivityKind::Thinking { text },
    }
}

fn tool_status(state: &ToolState) -> Option<ActivityStatus> {
    match state {
        ToolState::Pending { .. } => None,
        ToolState::Running { .. } => Some(ActivityStatus::Running),
        ToolState::Completed { .. } => Some(ActivityStatus::Completed),
        ToolState::Error { .. } => Some(ActivityStatus::Failed),
        ToolState::Unknown => None,
    }
}

/// Maps a tool part into the activity t2code renders for it.
///
/// Tool metadata is untyped in the OpenAPI document, so only fields this backend recognises are
/// used; anything else stays a generic tool call instead of inventing values.
pub(crate) fn tool_activity(
    tool: &str,
    state: &ToolState,
    part_metadata: Option<&Value>,
) -> AgentActivity {
    let status = tool_status(state);
    let metadata = merge_metadata(part_metadata, state.metadata());
    let input = state.input().unwrap_or(Value::Null);
    let output = state
        .output()
        .or_else(|| string_field(&metadata, &["output"]).map(str::to_owned));

    let kind = match tool.to_ascii_lowercase().as_str() {
        "bash" | "shell" | "execute" | "command" => {
            let command = command_input(&input, state.title());
            AgentActivityKind::CommandExecution {
                display_command: display_command(&command),
                command,
                output,
                exit_code: exit_code(&metadata),
            }
        }
        "read" | "read_file" => AgentActivityKind::Read {
            name: tool_name(tool, state.title(), &input),
            input,
            output,
        },
        "grep" | "glob" | "list" | "search" | "find" => AgentActivityKind::Search {
            name: tool_name(tool, state.title(), &input),
            input,
            output,
        },
        "webfetch" | "fetch" | "websearch" | "mcp-websearch" => AgentActivityKind::Fetch {
            name: tool_name(tool, state.title(), &input),
            input,
            output,
        },
        "edit" | "write" | "patch" | "multiedit" | "apply_patch" => {
            match file_change(&input, &metadata) {
                Some(change) => AgentActivityKind::FileChange { change },
                None => AgentActivityKind::ToolCall {
                    name: tool_name(tool, state.title(), &input),
                    input,
                    output,
                },
            }
        }
        _ => AgentActivityKind::ToolCall {
            name: tool_name(tool, state.title(), &input),
            input,
            output,
        },
    };
    AgentActivity { status, kind }
}

fn tool_name(tool: &str, title: Option<&str>, input: &Value) -> String {
    let name = tool.trim();
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    if input.is_null() {
        return title.unwrap_or(name).to_owned();
    }
    if name.is_empty() {
        return title.unwrap_or("Tool").to_owned();
    }
    name.to_owned()
}

fn merge_metadata(part_metadata: Option<&Value>, state_metadata: Option<&Value>) -> Value {
    let mut merged = serde_json::Map::new();
    for source in [part_metadata, state_metadata].into_iter().flatten() {
        if let Value::Object(map) = source {
            for (key, value) in map {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(merged)
}

fn string_field<'a>(metadata: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| metadata.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn command_input(input: &Value, title: Option<&str>) -> String {
    for key in ["command", "cmd"] {
        match input.get(key) {
            Some(Value::String(command)) if !command.trim().is_empty() => {
                return command.clone();
            }
            Some(Value::Array(parts)) => {
                let strings = parts.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                if strings.len() == parts.len() && !strings.is_empty() {
                    if let Ok(joined) = shlex::try_join(strings.iter().copied()) {
                        return joined;
                    }
                    return strings.join(" ");
                }
            }
            _ => {}
        }
    }
    title.unwrap_or_default().to_owned()
}

/// Extracts the inner script from common POSIX shell wrappers for compact display.
fn display_command(command: &str) -> Option<String> {
    let arguments = shlex::split(command)?;
    let [shell, flag, script] = arguments.as_slice() else {
        return None;
    };
    let shell = std::path::Path::new(shell).file_name()?.to_str()?;
    if matches!(shell, "zsh" | "bash" | "sh") && matches!(flag.as_str(), "-lc" | "-c") {
        Some(script.clone())
    } else {
        None
    }
}

fn exit_code(metadata: &Value) -> Option<i32> {
    ["exit", "exitCode", "exit_code"]
        .into_iter()
        .find_map(|key| metadata.get(key).and_then(Value::as_i64))
        .and_then(|code| i32::try_from(code).ok())
}

fn file_change(input: &Value, metadata: &Value) -> Option<FileChange> {
    let filediff = metadata.get("filediff");
    let path = filediff
        .and_then(|filediff| string_field(filediff, &["file", "path"]))
        .or_else(|| string_field(metadata, &["filepath", "file", "path"]))
        .or_else(|| string_field(input, &["filePath", "file_path", "path", "file"]))?
        .to_owned();
    let diff = filediff
        .and_then(|filediff| string_field(filediff, &["patch", "diff"]))
        .or_else(|| string_field(metadata, &["diff", "patch"]))
        .unwrap_or_default()
        .to_owned();
    let kind = match filediff
        .and_then(|filediff| filediff.get("status"))
        .and_then(Value::as_str)
    {
        Some("added") => FileChangeKind::Added,
        Some("deleted") => FileChangeKind::Deleted,
        Some("modified") => FileChangeKind::Modified,
        _ => {
            // `write` reports whether the file existed and `edit` reports an empty old string when
            // it created the file; nothing else in the protocol distinguishes the two.
            let created = metadata
                .get("exists")
                .and_then(Value::as_bool)
                .is_some_and(|exists| !exists)
                || input
                    .get("oldString")
                    .or_else(|| input.get("oldString"))
                    .or_else(|| input.get("old_string"))
                    .and_then(Value::as_str)
                    .is_some_and(|old| old.is_empty());
            if created {
                FileChangeKind::Added
            } else {
                FileChangeKind::Modified
            }
        }
    };
    Some(FileChange { path, kind, diff })
}

/// Builds the approval prompt shown for a permission request.
pub(crate) fn approval_description(
    permission: &Permission,
    tool: Option<(&str, &Value)>,
) -> String {
    let action = permission.permission.trim();
    let metadata = &permission.metadata;
    let command = string_field(metadata, &["command", "cmd"])
        .map(str::to_owned)
        .or_else(|| {
            tool.and_then(|(_, input)| {
                ["command", "cmd"]
                    .into_iter()
                    .find_map(|key| input.get(key).and_then(Value::as_str))
                    .map(str::to_owned)
            })
        });
    let path = string_field(metadata, &["filepath", "file", "path"])
        .or_else(|| {
            tool.and_then(|(_, input)| {
                string_field(input, &["filePath", "file_path", "path", "file"])
            })
        })
        .map(str::to_owned);

    let mut description = match (command, path) {
        (Some(command), _) => {
            let display = display_command(&command);
            format!("$ {}", display.as_deref().unwrap_or(&command))
        }
        (None, Some(path)) => path,
        (None, None) => match tool {
            Some((name, _)) if !name.trim().is_empty() => name.to_owned(),
            _ if !action.is_empty() => action.to_owned(),
            _ => "Approve agent action".to_owned(),
        },
    };

    let patterns = permission
        .patterns
        .iter()
        .map(|pattern| pattern.trim())
        .filter(|pattern| !pattern.is_empty() && !description.contains(pattern))
        .fold(Vec::new(), |mut collected, pattern| {
            if !collected.iter().any(|seen: &String| seen == pattern) {
                collected.push(pattern.to_owned());
            }
            collected
        });
    if !patterns.is_empty() {
        description.push_str("\n\n");
        description.push_str(&patterns.join("\n"));
    }
    description
}

/// Rebuilds the transcript of one stored message.
pub(crate) fn replay_message(message: &MessageWithParts) -> Vec<ThreadMessage> {
    if message.info.is_user() {
        return replay_user_message(message);
    }

    let mut items = Vec::new();
    for (index, part) in message.parts.iter().enumerate() {
        match part {
            Part::Text {
                id,
                text,
                synthetic,
                ignored,
                ..
            } => {
                if synthetic.unwrap_or(false) || ignored.unwrap_or(false) || text.is_empty() {
                    continue;
                }
                items.push(ThreadMessage {
                    id: item_id(id, &message.info.id, "text", index),
                    content: ThreadMessageContent::Assistant { text: text.clone() },
                });
            }
            Part::Reasoning { id, text, .. } => {
                if text.is_empty() {
                    continue;
                }
                items.push(ThreadMessage {
                    id: item_id(id, &message.info.id, "reasoning", index),
                    content: ThreadMessageContent::Activity(thinking(
                        text.clone(),
                        ActivityStatus::Completed,
                    )),
                });
            }
            Part::Tool {
                id,
                call_id,
                tool,
                state,
                metadata,
                ..
            } => {
                let id = if id.is_empty() { call_id } else { id };
                items.push(ThreadMessage {
                    id: item_id(id, &message.info.id, "tool", index),
                    content: ThreadMessageContent::Activity(tool_activity(
                        tool,
                        state,
                        metadata.as_ref(),
                    )),
                });
            }
            _ => {}
        }
    }
    items
}

fn replay_user_message(message: &MessageWithParts) -> Vec<ThreadMessage> {
    let mut text = String::new();
    let mut images = Vec::new();
    for part in &message.parts {
        match part {
            Part::Text {
                text: part_text,
                synthetic,
                ignored,
                ..
            } => {
                if synthetic.unwrap_or(false) || ignored.unwrap_or(false) {
                    continue;
                }
                text.push_str(part_text);
            }
            Part::File { mime, url, .. } => {
                if let Some(image) = prompt_image(mime, url) {
                    images.push(image);
                }
            }
            _ => {}
        }
    }
    if text.trim().is_empty() && images.is_empty() {
        return Vec::new();
    }
    vec![ThreadMessage {
        id: TranscriptMessageId::from(message.info.id.clone()),
        content: ThreadMessageContent::User { text, images },
    }]
}

fn prompt_image(mime: &str, url: &str) -> Option<PromptImage> {
    if !mime.starts_with("image/") {
        return None;
    }
    let (header, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    let mime_type = header.split(';').next().unwrap_or(mime);
    let data = BASE64_STANDARD.decode(data).ok()?;
    Some(PromptImage {
        mime_type: mime_type.to_owned(),
        data: data.into(),
    })
}

fn item_id(id: &str, message_id: &str, fallback: &str, index: usize) -> TranscriptMessageId {
    if !id.is_empty() {
        return TranscriptMessageId::from(id.to_owned());
    }
    TranscriptMessageId::from(format!("{message_id}:{fallback}:{index}"))
}

/// Builds the structured request t2code shows for an OpenCode question.
pub(crate) fn elicitation_request(
    id: String,
    request: &QuestionRequest,
) -> Option<t2code_harness::ElicitationRequest> {
    use std::collections::BTreeMap;

    use t2code_harness::{
        ElicitationField, ElicitationFieldKind, ElicitationForm, ElicitationMode,
        ElicitationOption, ElicitationRequest,
    };

    if request.questions.is_empty() {
        return None;
    }
    let fields = request
        .questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let options = question
                .options
                .iter()
                .map(|option| ElicitationOption {
                    value: option.label.clone(),
                    title: if option.description.trim().is_empty() {
                        option.label.clone()
                    } else {
                        format!("{} — {}", option.label, option.description)
                    },
                })
                .collect::<Vec<_>>();
            let kind = if question.multiple {
                ElicitationFieldKind::MultiSelect {
                    options,
                    default: Vec::new(),
                    min_items: None,
                    max_items: None,
                }
            } else {
                ElicitationFieldKind::SingleSelect {
                    options,
                    default: None,
                }
            };
            ElicitationField {
                name: question_field_name(index),
                title: Some(if question.header.trim().is_empty() {
                    question.question.clone()
                } else {
                    question.header.clone()
                }),
                description: Some(question.question.clone()).filter(|text| !text.trim().is_empty()),
                required: true,
                kind,
            }
        })
        .collect::<Vec<_>>();

    let title = request
        .questions
        .first()
        .map(|question| question.header.trim())
        .filter(|header| !header.is_empty())
        .map(str::to_owned);
    let description = request
        .questions
        .first()
        .map(|question| question.question.trim())
        .filter(|question| !question.is_empty())
        .map(str::to_owned);

    Some(ElicitationRequest {
        id,
        message: title
            .clone()
            .or_else(|| description.clone())
            .unwrap_or_else(|| "OpenCode needs input".to_owned()),
        blocks_turn: true,
        mode: ElicitationMode::Form(ElicitationForm {
            title,
            description,
            fields,
            custom_answers: BTreeMap::new(),
        }),
    })
}

fn question_field_name(index: usize) -> String {
    format!("question-{index}")
}

/// Turns an answered question form back into the answer list the server expects.
pub(crate) fn question_answers(
    question_count: usize,
    values: &std::collections::BTreeMap<String, t2code_harness::ElicitationValue>,
) -> Vec<Vec<String>> {
    use t2code_harness::ElicitationValue;

    (0..question_count)
        .map(|index| {
            let value = values.get(&question_field_name(index));
            match value {
                Some(ElicitationValue::StringArray(items)) => items.clone(),
                Some(ElicitationValue::String(item)) => vec![item.clone()],
                Some(ElicitationValue::Integer(number)) => vec![number.to_string()],
                Some(ElicitationValue::Number(number)) => vec![number.to_string()],
                Some(ElicitationValue::Boolean(flag)) => vec![flag.to_string()],
                None => Vec::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn part(value: serde_json::Value) -> Part {
        serde_json::from_value(value).unwrap()
    }

    fn text_of(event: &RunEvent) -> String {
        match event {
            RunEvent::AssistantTextDelta { delta, .. } => delta.clone(),
            other => panic!("expected a text delta, got {other:?}"),
        }
    }

    #[test]
    fn turns_extending_snapshots_into_deltas_and_rewrites_into_replacements() {
        let mut reducer = Reducer::default();
        assert!(
            reducer
                .part_updated(part(
                    json!({"id": "prt_1", "type": "text", "text": "Hello"})
                ))
                .iter()
                .map(text_of)
                .eq(["Hello".to_owned()])
        );

        let events = reducer.part_updated(part(
            json!({"id": "prt_1", "type": "text", "text": "Hello world"}),
        ));
        assert_eq!(events.len(), 1);
        assert_eq!(text_of(&events[0]), " world");

        assert!(
            reducer
                .part_updated(part(
                    json!({"id": "prt_1", "type": "text", "text": "Hello world"})
                ))
                .is_empty()
        );

        let rewritten = reducer.part_updated(part(
            json!({"id": "prt_1", "type": "text", "text": "Something else entirely"}),
        ));
        assert!(matches!(
            rewritten.as_slice(),
            [RunEvent::AssistantMessage { text, .. }] if text == "Something else entirely"
        ));
    }

    #[test]
    fn appends_field_deltas_for_text_and_reasoning_parts() {
        let mut reducer = Reducer::default();
        reducer.part_updated(part(json!({"id": "prt_1", "type": "text", "text": ""})));
        let delta = reducer.part_delta("prt_1", "text", "streamed");
        assert!(matches!(
            delta.as_slice(),
            [RunEvent::AssistantTextDelta { delta, .. }] if delta == "streamed"
        ));

        reducer.part_updated(part(
            json!({"id": "prt_2", "type": "reasoning", "text": "think"}),
        ));
        let thinking = reducer.part_delta("prt_2", "text", "ing");
        assert!(matches!(
            thinking.as_slice(),
            [RunEvent::Activity { activity, .. }]
                if matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "thinking")
                    && activity.status == Some(ActivityStatus::Running)
        ));

        // Deltas for unknown parts are ignored rather than guessed at.
        assert!(reducer.part_delta("prt_missing", "text", "x").is_empty());
        assert!(reducer.part_delta("prt_1", "other", "x").is_empty());
    }

    #[test]
    fn completes_streaming_reasoning_when_the_turn_finishes() {
        let mut reducer = Reducer::default();
        reducer.part_updated(part(
            json!({"id": "prt_1", "type": "reasoning", "text": "thinking"}),
        ));
        let closed = reducer.finish_turn();
        assert!(matches!(
            closed.as_slice(),
            [RunEvent::Activity { activity, .. }]
                if activity.status == Some(ActivityStatus::Completed)
        ));
        assert!(reducer.finish_turn().is_empty());
    }

    #[test]
    fn maps_shell_output_exit_codes_and_wrapped_commands() {
        let activity = tool_activity(
            "bash",
            &serde_json::from_value(json!({
                "status": "completed",
                "input": {"command": "bash -lc 'cargo test'"},
                "output": "ok\n",
                "title": "cargo test",
                "metadata": {"exit": 0}
            }))
            .unwrap(),
            None,
        );
        assert_eq!(activity.status, Some(ActivityStatus::Completed));
        let AgentActivityKind::CommandExecution {
            command,
            display_command,
            output,
            exit_code,
        } = activity.kind
        else {
            panic!("expected a command execution");
        };
        assert_eq!(command, "bash -lc 'cargo test'");
        assert_eq!(display_command.as_deref(), Some("cargo test"));
        assert_eq!(output.as_deref(), Some("ok\n"));
        assert_eq!(exit_code, Some(0));

        let failed = tool_activity(
            "bash",
            &serde_json::from_value(json!({
                "status": "error",
                "input": {"command": "false"},
                "error": "exit status 1"
            }))
            .unwrap(),
            None,
        );
        assert_eq!(failed.status, Some(ActivityStatus::Failed));
        let AgentActivityKind::CommandExecution { output, .. } = failed.kind else {
            panic!("expected a command execution");
        };
        assert_eq!(output.as_deref(), Some("exit status 1"));
    }

    #[test]
    fn maps_edits_with_diffs_and_writes_without_them() {
        let edit = tool_activity(
            "edit",
            &serde_json::from_value(json!({
                "status": "completed",
                "input": {"filePath": "/repo/src/lib.rs"},
                "title": "src/lib.rs",
                "output": "Edit applied successfully.",
                "metadata": {"diff": "@@ -1 +1 @@", "filediff": {"file": "/repo/src/lib.rs", "patch": "@@ -1 +1 @@", "additions": 1, "deletions": 1}}
            }))
            .unwrap(),
            None,
        );
        let AgentActivityKind::FileChange { change } = edit.kind else {
            panic!("expected a file change");
        };
        assert_eq!(change.path, "/repo/src/lib.rs");
        assert_eq!(change.kind, FileChangeKind::Modified);
        assert_eq!(change.diff, "@@ -1 +1 @@");

        let write = tool_activity(
            "write",
            &serde_json::from_value(json!({
                "status": "completed",
                "input": {"filePath": "/repo/new.rs", "content": "fn main() {}"},
                "title": "new.rs",
                "metadata": {"filepath": "/repo/new.rs", "exists": false}
            }))
            .unwrap(),
            None,
        );
        let AgentActivityKind::FileChange { change } = write.kind else {
            panic!("expected a file change");
        };
        assert_eq!(change.path, "/repo/new.rs");
        assert_eq!(change.kind, FileChangeKind::Added);
        assert!(change.diff.is_empty());
    }

    #[test]
    fn leaves_unrecognised_tools_as_generic_tool_calls() {
        let activity = tool_activity(
            "todowrite",
            &serde_json::from_value(json!({
                "status": "running",
                "input": {"todos": []},
                "title": "updating todos"
            }))
            .unwrap(),
            Some(&json!({"detail": 1})),
        );
        assert_eq!(activity.status, Some(ActivityStatus::Running));
        let AgentActivityKind::ToolCall { name, input, .. } = activity.kind else {
            panic!("expected a tool call");
        };
        assert_eq!(name, "todowrite");
        assert_eq!(input, json!({"todos": []}));

        // A write without a usable path falls back to a tool call rather than inventing a path.
        let no_path = tool_activity(
            "edit",
            &serde_json::from_value(json!({"status": "pending", "input": {"raw": "{}"}})).unwrap(),
            None,
        );
        assert!(matches!(no_path.kind, AgentActivityKind::ToolCall { .. }));
    }

    #[test]
    fn replays_user_and_assistant_messages_in_order() {
        let user: MessageWithParts = serde_json::from_value(json!({
            "info": {"id": "msg_1", "role": "user"},
            "parts": [
                {"id": "prt_1", "type": "text", "text": "what is this"},
                {"id": "prt_2", "type": "file", "mime": "image/png", "url": "data:image/png;base64,cG5n"}
            ]
        }))
        .unwrap();
        let messages = replay_message(&user);
        assert_eq!(messages.len(), 1);
        let ThreadMessageContent::User { text, images } = &messages[0].content else {
            panic!("expected a user message");
        };
        assert_eq!(text, "what is this");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].data.as_ref(), b"png");

        let assistant: MessageWithParts = serde_json::from_value(json!({
            "info": {"id": "msg_2", "role": "assistant"},
            "parts": [
                {"id": "prt_3", "type": "reasoning", "text": "thinking"},
                {"id": "prt_4", "type": "text", "text": "It is a test."},
                {"id": "prt_5", "type": "tool", "callID": "call_1", "tool": "read",
                 "state": {"status": "completed", "input": {"filePath": "a.rs"}, "output": "x", "title": "a.rs"}},
                {"id": "prt_6", "type": "text", "text": "ignored", "synthetic": true},
                {"id": "prt_7", "type": "step-finish", "reason": "stop", "cost": 0, "tokens": {}}
            ]
        }))
        .unwrap();
        let messages = replay_message(&assistant);
        assert_eq!(messages.len(), 3);
        assert!(matches!(
            &messages[0].content,
            ThreadMessageContent::Activity(activity)
                if matches!(activity.kind, AgentActivityKind::Thinking { .. })
        ));
        assert!(matches!(
            &messages[1].content,
            ThreadMessageContent::Assistant { text } if text == "It is a test."
        ));
        assert!(matches!(
            &messages[2].content,
            ThreadMessageContent::Activity(activity)
                if matches!(activity.kind, AgentActivityKind::Read { .. })
        ));
    }

    #[test]
    fn maps_questions_to_a_form_and_back_to_answers() {
        use t2code_harness::{ElicitationAction, ElicitationMode, ElicitationValue};

        let request: QuestionRequest = serde_json::from_value(json!({
            "id": "que_1",
            "sessionID": "ses_1",
            "questions": [
                {"question": "Which file?", "header": "File", "custom": true,
                 "options": [{"label": "a.rs", "description": "the source"}, {"label": "b.rs", "description": ""}]},
                {"question": "Which tests?", "header": "Tests", "multiple": true,
                 "options": [{"label": "unit", "description": ""}]}
            ]
        }))
        .unwrap();
        let elicitation = elicitation_request("1".to_owned(), &request).unwrap();
        assert_eq!(elicitation.message, "File");
        assert!(elicitation.blocks_turn);
        let ElicitationMode::Form(form) = &elicitation.mode else {
            panic!("expected a form");
        };
        assert_eq!(form.fields.len(), 2);
        assert_eq!(form.fields[0].name, "question-0");
        assert_eq!(form.fields[0].label(), "File");
        assert!(matches!(
            &form.fields[0].kind,
            t2code_harness::ElicitationFieldKind::SingleSelect { options, .. }
                if options.len() == 2 && options[0].value == "a.rs"
        ));
        assert!(matches!(
            &form.fields[1].kind,
            t2code_harness::ElicitationFieldKind::MultiSelect { options, .. } if options.len() == 1
        ));

        let mut values = std::collections::BTreeMap::new();
        values.insert(
            "question-0".to_owned(),
            ElicitationValue::String("a.rs".to_owned()),
        );
        values.insert(
            "question-1".to_owned(),
            ElicitationValue::StringArray(vec!["unit".to_owned()]),
        );
        let answers = question_answers(2, &values);
        assert_eq!(
            answers,
            vec![vec!["a.rs".to_owned()], vec!["unit".to_owned()]]
        );

        assert_eq!(
            question_answers(1, &std::collections::BTreeMap::new()),
            vec![Vec::<String>::new()]
        );
        assert!(matches!(
            ElicitationAction::Decline,
            ElicitationAction::Decline
        ));
    }

    #[test]
    fn describes_shell_file_and_generic_approvals() {
        let permission: Permission = serde_json::from_value(json!({
            "id": "per_1", "sessionID": "ses_1", "permission": "bash",
            "patterns": ["git status"], "metadata": {"command": "bash -lc 'git status'"}, "always": []
        }))
        .unwrap();
        let description = approval_description(&permission, None);
        assert_eq!(description, "$ git status");

        let edit: Permission = serde_json::from_value(json!({
            "id": "per_2", "sessionID": "ses_1", "permission": "edit",
            "patterns": ["src/lib.rs"], "metadata": {"filepath": "/repo/src/lib.rs"}, "always": []
        }))
        .unwrap();
        assert_eq!(approval_description(&edit, None), "/repo/src/lib.rs");

        let generic: Permission = serde_json::from_value(json!({
            "id": "per_3", "sessionID": "ses_1", "permission": "webfetch",
            "patterns": ["https://example.com"], "metadata": {}, "always": []
        }))
        .unwrap();
        assert_eq!(
            approval_description(&generic, None),
            "webfetch\n\nhttps://example.com"
        );
    }
}
