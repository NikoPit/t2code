//! Reduction of app-server item notifications into transcript events.

use std::collections::HashMap;

use base64::{Engine, prelude::BASE64_STANDARD};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, PromptImage, RunEvent, ThreadMessage,
    ThreadMessageContent, TranscriptMessageId,
};

use crate::{
    activity::{self, ItemOverrides},
    schema::{ReasoningItem, ThreadItem},
};

/// Tracks item state across one live turn and emits the events the transcript renders.
///
/// Codex reports an item twice (`item/started` then `item/completed`) and streams text in between.
/// Reasoning and command output arrive as deltas, so their text is accumulated here and re-emitted
/// with each change; everything else maps straight from the reported item.
#[derive(Default)]
pub(crate) struct LiveTranscript {
    activity_ids: HashMap<String, Vec<TranscriptMessageId>>,
    output: HashMap<String, String>,
    thinking: HashMap<String, String>,
    open_thinking: Option<String>,
}

impl LiveTranscript {
    pub(crate) fn item_started(&mut self, item: ThreadItem) -> Vec<RunEvent> {
        match &item {
            ThreadItem::Reasoning(reasoning) => {
                let events = self.close_thinking().into_iter().collect::<Vec<_>>();
                self.open_thinking = Some(reasoning.id.clone());
                self.thinking.entry(reasoning.id.clone()).or_default();
                events
            }
            ThreadItem::UserMessage(_) | ThreadItem::AgentMessage(_) => {
                self.close_thinking().into_iter().collect()
            }
            _ => {
                let mut events = self.close_thinking().into_iter().collect::<Vec<_>>();
                events.extend(self.emit_activities(&item));
                events
            }
        }
    }

    pub(crate) fn item_completed(&mut self, item: ThreadItem) -> Vec<RunEvent> {
        match item {
            ThreadItem::Reasoning(reasoning) => self.complete_reasoning(reasoning),
            ThreadItem::AgentMessage(message) => {
                let mut events = self.close_thinking().into_iter().collect::<Vec<_>>();
                if !message.text.is_empty() {
                    events.push(RunEvent::AssistantMessage {
                        item_id: TranscriptMessageId::from(message.id),
                        text: message.text,
                    });
                }
                events
            }
            ThreadItem::UserMessage(_) => self.close_thinking().into_iter().collect(),
            item => self.emit_activities(&item),
        }
    }

    pub(crate) fn agent_message_delta(&mut self, item_id: &str, delta: &str) -> Vec<RunEvent> {
        if delta.is_empty() {
            return Vec::new();
        }
        let mut events = self.close_thinking().into_iter().collect::<Vec<_>>();
        events.push(RunEvent::AssistantTextDelta {
            item_id: TranscriptMessageId::from(item_id.to_owned()),
            delta: delta.to_owned(),
        });
        events
    }

    /// Appends streamed command output and re-emits the running activity.
    pub(crate) fn command_output_delta(&mut self, item: &ThreadItem, delta: &str) -> Vec<RunEvent> {
        self.output
            .entry(item.id().to_owned())
            .or_default()
            .push_str(delta);
        self.emit_activities(item)
    }

    pub(crate) fn reasoning_delta(&mut self, item_id: &str, delta: &str) -> Vec<RunEvent> {
        let text = self.thinking.entry(item_id.to_owned()).or_default();
        text.push_str(delta);
        self.open_thinking = Some(item_id.to_owned());
        self.thinking_activity(item_id, ActivityStatus::Running)
    }

    /// Starts a new summary paragraph, which is shown separated from the previous one.
    pub(crate) fn reasoning_part_added(&mut self, item_id: &str) -> Vec<RunEvent> {
        let text = self.thinking.entry(item_id.to_owned()).or_default();
        if !text.is_empty() && !text.ends_with("\n\n") {
            text.push_str("\n\n");
        }
        Vec::new()
    }

    /// Completes the reasoning block that is still streaming, if any.
    pub(crate) fn finish(&mut self) -> Vec<RunEvent> {
        self.close_thinking().into_iter().collect()
    }

    fn complete_reasoning(&mut self, reasoning: ReasoningItem) -> Vec<RunEvent> {
        let mut events = Vec::new();
        if self.open_thinking.as_deref() == Some(reasoning.id.as_str()) {
            self.open_thinking = None;
        }
        let streamed = self.thinking.remove(&reasoning.id).unwrap_or_default();
        let text = activity::reasoning_text(&reasoning);
        let text = if text.is_empty() { streamed } else { text };
        if !text.is_empty() {
            events.push(RunEvent::Activity {
                item_id: TranscriptMessageId::from(reasoning.id),
                activity: AgentActivity {
                    status: Some(ActivityStatus::Completed),
                    kind: AgentActivityKind::Thinking { text },
                },
            });
        }
        events
    }

    fn close_thinking(&mut self) -> Option<RunEvent> {
        let item_id = self.open_thinking.take()?;
        let text = self.thinking.remove(&item_id).unwrap_or_default();
        if text.is_empty() {
            return None;
        }
        Some(RunEvent::Activity {
            item_id: TranscriptMessageId::from(item_id),
            activity: AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::Thinking { text },
            },
        })
    }

    fn thinking_activity(&self, item_id: &str, status: ActivityStatus) -> Vec<RunEvent> {
        let text = self.thinking.get(item_id).cloned().unwrap_or_default();
        if text.is_empty() {
            return Vec::new();
        }
        vec![RunEvent::Activity {
            item_id: TranscriptMessageId::from(item_id.to_owned()),
            activity: AgentActivity {
                status: Some(status),
                kind: AgentActivityKind::Thinking { text },
            },
        }]
    }

    fn emit_activities(&mut self, item: &ThreadItem) -> Vec<RunEvent> {
        let output = self.output.get(item.id()).cloned();
        let activities = activity::item_activities(
            item,
            ItemOverrides {
                output: output.as_deref(),
            },
        );
        let key = item.id().to_owned();
        let previous = self.activity_ids.remove(&key).unwrap_or_default();
        let mut current = Vec::with_capacity(activities.len());
        let mut events = Vec::with_capacity(activities.len());
        for (item_id, activity) in activities {
            current.push(item_id.clone());
            events.push(RunEvent::Activity { item_id, activity });
        }
        for stale in previous {
            if !current.contains(&stale) {
                events.push(RunEvent::ActivityRemoved { item_id: stale });
            }
        }
        self.activity_ids.insert(key, current);
        events
    }
}

/// Appends the messages a loaded thread's items replay into.
pub(crate) fn replay(
    items: impl IntoIterator<Item = ThreadItem>,
    messages: &mut Vec<ThreadMessage>,
) {
    for item in items {
        match item {
            ThreadItem::UserMessage(message) => push_user_message(message, messages),
            ThreadItem::AgentMessage(message) => {
                if !message.text.is_empty() {
                    messages.push(ThreadMessage {
                        id: TranscriptMessageId::from(message.id),
                        content: ThreadMessageContent::Assistant { text: message.text },
                    });
                }
            }
            ThreadItem::Reasoning(reasoning) => {
                let text = activity::reasoning_text(&reasoning);
                if !text.is_empty() {
                    push_activity(
                        TranscriptMessageId::from(reasoning.id),
                        AgentActivity {
                            status: Some(ActivityStatus::Completed),
                            kind: AgentActivityKind::Thinking { text },
                        },
                        messages,
                    );
                }
            }
            item => {
                for (id, activity) in activity::item_activities(&item, ItemOverrides::default()) {
                    push_activity(id, activity, messages);
                }
            }
        }
    }
}

fn push_activity(
    id: TranscriptMessageId,
    activity: AgentActivity,
    messages: &mut Vec<ThreadMessage>,
) {
    let message = ThreadMessage {
        id,
        content: ThreadMessageContent::Activity(activity),
    };
    match messages.iter_mut().find(|item| item.id == message.id) {
        Some(existing) => *existing = message,
        None => messages.push(message),
    }
}

fn push_user_message(message: crate::schema::UserMessageItem, messages: &mut Vec<ThreadMessage>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for content in &message.content {
        match content.kind.as_str() {
            "text" => {
                if let Some(part) = &content.text {
                    text.push_str(part);
                }
            }
            "image" => {
                if let Some(image) = content.url.as_deref().and_then(image_from_data_url) {
                    images.push(image);
                }
            }
            _ => {}
        }
    }
    if text.is_empty() && images.is_empty() {
        return;
    }
    messages.push(ThreadMessage {
        id: TranscriptMessageId::from(message.id),
        content: ThreadMessageContent::User { text, images },
    });
}

/// Decodes a prompt image that the backend stored as a `data:` URL.
pub(crate) fn image_from_data_url(url: &str) -> Option<PromptImage> {
    let (header, data) = url.split_once(";base64,")?;
    let mime_type = header.strip_prefix("data:")?;
    if !mime_type.starts_with("image/") {
        return None;
    }
    let data = BASE64_STANDARD.decode(data).ok()?;
    Some(PromptImage {
        mime_type: mime_type.to_owned(),
        data: data.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(value: serde_json::Value) -> ThreadItem {
        ThreadItem::parse(&value).expect("item parses")
    }

    #[test]
    fn streams_agent_messages_and_completes_them_with_the_final_text() {
        let mut transcript = LiveTranscript::default();
        assert!(
            transcript
                .item_started(item(json!({
                    "type": "agentMessage",
                    "id": "msg-1",
                    "text": "",
                })))
                .is_empty()
        );
        assert!(matches!(
            transcript.agent_message_delta("msg-1", "OK").as_slice(),
            [RunEvent::AssistantTextDelta { item_id, delta }]
                if item_id.as_str() == "msg-1" && delta == "OK"
        ));
        assert!(matches!(
            transcript
                .item_completed(item(json!({
                    "type": "agentMessage",
                    "id": "msg-1",
                    "text": "OK",
                })))
                .as_slice(),
            [RunEvent::AssistantMessage { item_id, text }]
                if item_id.as_str() == "msg-1" && text == "OK"
        ));
    }

    #[test]
    fn accumulates_reasoning_deltas_and_completes_the_block() {
        let mut transcript = LiveTranscript::default();
        assert!(
            transcript
                .item_started(item(json!({
                    "type": "reasoning",
                    "id": "rs-1",
                    "summary": [],
                    "content": [],
                })))
                .is_empty()
        );

        let first = transcript.reasoning_delta("rs-1", "Check the ");
        assert!(matches!(
            first.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "rs-1"
                    && activity.status == Some(ActivityStatus::Running)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Check the ")
        ));

        assert!(transcript.reasoning_part_added("rs-1").is_empty());
        let second = transcript.reasoning_delta("rs-1", "reducer.");
        assert!(matches!(
            second.as_slice(),
            [RunEvent::Activity { activity, .. }]
                if matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Check the \n\nreducer.")
        ));

        let completed = transcript.item_completed(item(json!({
            "type": "reasoning",
            "id": "rs-1",
            "summary": ["Check the reducer."],
            "content": [],
        })));
        assert!(matches!(
            completed.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "rs-1"
                    && activity.status == Some(ActivityStatus::Completed)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Check the reducer.")
        ));
        assert!(transcript.finish().is_empty());
    }

    #[test]
    fn finishing_a_turn_completes_the_open_reasoning_block() {
        let mut transcript = LiveTranscript::default();
        transcript.reasoning_delta("rs-1", "Half-formed");
        assert!(matches!(
            transcript.finish().as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "rs-1" && activity.status == Some(ActivityStatus::Completed)
        ));
        assert!(transcript.finish().is_empty());
    }

    #[test]
    fn an_agent_message_completes_the_open_reasoning_block_first() {
        let mut transcript = LiveTranscript::default();
        transcript.reasoning_delta("rs-1", "Thinking");
        let events = transcript.agent_message_delta("msg-1", "hi");
        assert!(matches!(
            events.as_slice(),
            [
                RunEvent::Activity { item_id, activity },
                RunEvent::AssistantTextDelta { .. }
            ] if item_id.as_str() == "rs-1"
                && activity.status == Some(ActivityStatus::Completed)
        ));
    }

    #[test]
    fn streamed_command_output_updates_the_running_activity() {
        let mut transcript = LiveTranscript::default();
        let command = item(json!({
            "type": "commandExecution",
            "id": "exec-1",
            "command": "cargo test",
            "status": "inProgress",
        }));
        assert!(matches!(
            transcript.item_started(command.clone()).as_slice(),
            [RunEvent::Activity { activity, .. }]
                if matches!(&activity.kind, AgentActivityKind::CommandExecution { output: None, .. })
        ));
        assert!(matches!(
            transcript
                .command_output_delta(&command, "running 1 test\n")
                .as_slice(),
            [RunEvent::Activity { activity, .. }]
                if matches!(
                    &activity.kind,
                    AgentActivityKind::CommandExecution { output: Some(output), .. }
                        if output == "running 1 test\n"
                )
        ));
    }

    #[test]
    fn replacing_file_change_activities_removes_the_stale_ids() {
        let mut transcript = LiveTranscript::default();
        let started = item(json!({
            "type": "fileChange",
            "id": "exec-2",
            "status": "inProgress",
            "changes": [{
                "path": "a.txt",
                "kind": {"type": "update", "move_path": null},
                "diff": "@@\n-a\n+b\n",
            }],
        }));
        assert_eq!(transcript.item_started(started).len(), 1);

        let completed = item(json!({
            "type": "fileChange",
            "id": "exec-2",
            "status": "completed",
            "changes": [{
                "path": "b.txt",
                "kind": {"type": "add"},
                "diff": "+c\n",
            }],
        }));
        let events = transcript.item_completed(completed);
        assert!(matches!(
            events.as_slice(),
            [RunEvent::Activity { item_id, .. }, RunEvent::ActivityRemoved { item_id: removed }]
                if item_id.as_str() == "exec-2:file:b.txt" && removed.as_str() == "exec-2:file:a.txt"
        ));
    }

    #[test]
    fn live_user_messages_are_not_echoed_into_the_transcript() {
        let mut transcript = LiveTranscript::default();
        let message = item(json!({
            "type": "userMessage",
            "id": "user-1",
            "content": [{"type": "text", "text": "hello", "text_elements": []}],
        }));
        assert!(transcript.item_started(message.clone()).is_empty());
        assert!(transcript.item_completed(message).is_empty());
    }

    #[test]
    fn replays_history_items_into_transcript_messages() {
        let mut messages = Vec::new();
        replay(
            [
                json!({
                    "type": "userMessage",
                    "id": "user-1",
                    "content": [
                        {"type": "text", "text": "Look at this", "text_elements": []},
                        {"type": "image", "url": "data:image/png;base64,aW1hZ2U="},
                    ],
                }),
                json!({"type": "reasoning", "id": "rs-1", "summary": ["Thinking"], "content": []}),
                json!({
                    "type": "agentMessage",
                    "id": "msg-1",
                    "text": "Done",
                }),
                json!({
                    "type": "commandExecution",
                    "id": "exec-1",
                    "command": "echo hi",
                    "status": "completed",
                    "aggregatedOutput": "hi\n",
                    "exitCode": 0,
                }),
            ]
            .into_iter()
            .map(item),
            &mut messages,
        );

        assert_eq!(messages.len(), 4);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::User {
                text: "Look at this".to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: b"image".to_vec().into(),
                }],
            }
        );
        assert!(matches!(
            &messages[1].content,
            ThreadMessageContent::Activity(activity)
                if activity.status == Some(ActivityStatus::Completed)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Thinking")
        ));
        assert_eq!(
            messages[2].content,
            ThreadMessageContent::Assistant {
                text: "Done".to_owned(),
            }
        );
        assert!(matches!(
            &messages[3].content,
            ThreadMessageContent::Activity(activity)
                if matches!(
                    &activity.kind,
                    AgentActivityKind::CommandExecution { output: Some(output), exit_code: Some(0), .. }
                        if output == "hi\n"
                )
        ));
    }

    #[test]
    fn keeps_non_image_data_urls_as_text() {
        let mut messages = Vec::new();
        replay(
            [item(json!({
                "type": "userMessage",
                "id": "user-1",
                "content": [
                    {"type": "text", "text": "see this", "text_elements": []},
                    {"type": "image", "url": "data:audio/wav;base64,aW1hZ2U="},
                    {"type": "localImage", "path": "/tmp/a.png"},
                ],
            }))],
            &mut messages,
        );
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::User {
                text: "see this".to_owned(),
                images: Vec::new(),
            }
        );
    }
}
