use std::collections::HashMap;

use agent_client_protocol::v1::schema::{ContentBlock, ContentChunk, SessionUpdate, ToolCall};
use t2code_harness::{AgentActivity, RunEvent, ThreadMessage, ThreadMessageContent};

use crate::activity;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
}

/// One normalizer supplies both history snapshots and live events.
#[derive(Default)]
pub(super) struct History {
    messages: Vec<ThreadMessage>,
    calls: HashMap<String, ToolCall>,
    next_id: usize,
    last_text: Option<(Role, String)>,
}

impl History {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn messages(&self) -> Vec<ThreadMessage> {
        self.messages.clone()
    }

    pub fn begin_prompt(&mut self, text: String) {
        self.last_text = None;
        self.text(Role::User, ContentChunk::new(ContentBlock::from(text)));
        self.last_text = None;
    }

    fn text(&mut self, role: Role, chunk: ContentChunk) -> Vec<RunEvent> {
        let ContentBlock::Text(chunk_text) = chunk.content else {
            return Vec::new();
        };
        let id = if let Some(id) = chunk.message_id {
            format!("acp:message:remote:{id}")
        } else if let Some((last_role, id)) = &self.last_text
            && *last_role == role
        {
            id.clone()
        } else {
            self.next_id += 1;
            format!("acp:message:local:{}", self.next_id)
        };
        self.last_text = Some((role, id.clone()));

        let existing = self.messages.iter_mut().find(|message| message.id == id);
        if let Some(message) = existing {
            match &mut message.content {
                ThreadMessageContent::User { text } | ThreadMessageContent::Assistant { text } => {
                    text.push_str(&chunk_text.text);
                }
                _ => {}
            }
        } else {
            let content = match role {
                Role::User => ThreadMessageContent::User {
                    text: chunk_text.text.clone(),
                },
                Role::Assistant => ThreadMessageContent::Assistant {
                    text: chunk_text.text.clone(),
                },
            };
            self.messages.push(ThreadMessage {
                id: id.clone(),
                content,
            });
        }
        match role {
            Role::User => Vec::new(),
            Role::Assistant => vec![RunEvent::AssistantTextDelta {
                item_id: id,
                delta: chunk_text.text,
            }],
        }
    }

    fn activities(&mut self, activities: Vec<(String, AgentActivity)>) -> Vec<RunEvent> {
        self.last_text = None;
        activities
            .into_iter()
            .map(|(id, activity)| {
                let id = format!("acp:tool:{id}");
                let message = ThreadMessage {
                    id: id.clone(),
                    content: ThreadMessageContent::Activity(activity.clone()),
                };
                if let Some(existing) = self.messages.iter_mut().find(|message| message.id == id) {
                    *existing = message;
                } else {
                    self.messages.push(message);
                }
                RunEvent::Activity {
                    item_id: id,
                    activity,
                }
            })
            .collect()
    }

    pub fn apply(&mut self, update: SessionUpdate, live: bool) -> Vec<RunEvent> {
        match update {
            // The app records submitted prompts. Agents may echo them during a run.
            SessionUpdate::UserMessageChunk(chunk) if !live => self.text(Role::User, chunk),
            SessionUpdate::AgentMessageChunk(chunk) => self.text(Role::Assistant, chunk),
            SessionUpdate::ToolCall(call) => {
                let events = self.activities(activity::from_tool_call(&call));
                self.calls.insert(call.tool_call_id.to_string(), call);
                events
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let call = activity::merge_update(&mut self.calls, update);
                self.activities(activity::from_tool_call(&call))
            }
            _ => Vec::new(),
        }
    }
}
