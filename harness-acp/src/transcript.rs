use std::collections::HashMap;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    CompactionId, CompactionStatus, CompactionSummaryChunk, CompactionUpdate, ContentBlock,
    ContentChunk, EmbeddedResourceResource, Notice, NoticeSeverity, SessionUpdate, ToolCall,
    ToolCallId, ToolCallUpdate,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, AgentStatus, ContextCost, ContextUsage,
    PromptImage, RunEvent, ThreadMessage, ThreadMessageContent, TranscriptMessageId,
};

use crate::activity::{ToolCallTerminalMeta, tool_call_activities};

struct ToolCallState {
    tool_call: ToolCall,
    terminal_meta: ToolCallTerminalMeta,
    activity_ids: Vec<TranscriptMessageId>,
}

impl ToolCallState {
    fn from_tool_call(tool_call: ToolCall) -> Self {
        let mut terminal_meta = ToolCallTerminalMeta::default();
        terminal_meta.merge_meta(tool_call.meta.as_ref());
        Self {
            tool_call,
            terminal_meta,
            activity_ids: Vec::new(),
        }
    }

    fn apply_update(&mut self, update: ToolCallUpdate) {
        self.tool_call.update(update.fields);
        self.terminal_meta.merge_meta(update.meta.as_ref());
    }

    fn refresh_activities(
        &mut self,
    ) -> (
        Vec<(TranscriptMessageId, AgentActivity)>,
        Vec<TranscriptMessageId>,
    ) {
        let activities = tool_call_activities(&self.tool_call, &self.terminal_meta);
        let previous = std::mem::take(&mut self.activity_ids);
        self.activity_ids
            .extend(activities.iter().map(|(id, _)| id.clone()));
        let removed = previous
            .into_iter()
            .filter(|id| !self.activity_ids.contains(id))
            .collect();
        (activities, removed)
    }

    fn live_events(&mut self) -> impl Iterator<Item = RunEvent> {
        let (activities, removed) = self.refresh_activities();
        activities
            .into_iter()
            .map(|(item_id, activity)| RunEvent::Activity { item_id, activity })
            .chain(
                removed
                    .into_iter()
                    .map(|item_id| RunEvent::ActivityRemoved { item_id }),
            )
    }

    fn replay_messages(&mut self, messages: &mut Vec<ThreadMessage>) {
        let (activities, removed) = self.refresh_activities();
        if !removed.is_empty() {
            messages.retain(|message| !removed.contains(&message.id));
        }
        for (id, activity) in activities {
            upsert_message(
                messages,
                ThreadMessage {
                    id,
                    content: ThreadMessageContent::Activity(activity),
                },
            );
        }
    }
}

/// One streamed reasoning block. Chunks append to `text` until the block is finished.
struct ThoughtState {
    item_id: TranscriptMessageId,
    text: String,
}

impl ThoughtState {
    fn activity(&self, status: ActivityStatus) -> AgentActivity {
        AgentActivity {
            status: Some(status),
            kind: AgentActivityKind::Thinking {
                text: self.text.clone(),
            },
        }
    }

    fn event(&self, status: ActivityStatus) -> RunEvent {
        RunEvent::Activity {
            item_id: self.item_id.clone(),
            activity: self.activity(status),
        }
    }

    fn message(&self, status: ActivityStatus) -> ThreadMessage {
        ThreadMessage {
            id: self.item_id.clone(),
            content: ThreadMessageContent::Activity(self.activity(status)),
        }
    }
}

struct CompactionState {
    status: ActivityStatus,
    summary: String,
    error: Option<String>,
}

impl CompactionState {
    fn from_update(update: CompactionUpdate) -> Self {
        let mut state = Self {
            status: compaction_status(update.status),
            summary: String::new(),
            error: None,
        };
        state.apply_patch(update.summary, update.error);
        state
    }

    fn apply_patch(
        &mut self,
        summary: MaybeUndefined<Vec<ContentBlock>>,
        error: MaybeUndefined<String>,
    ) {
        match summary {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => self.summary.clear(),
            MaybeUndefined::Value(blocks) => self.summary = content_blocks_text(&blocks),
        }
        match error {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => self.error = None,
            MaybeUndefined::Value(error) => self.error = Some(error),
        }
    }

    fn append_summary_chunk(&mut self, content: &ContentBlock) {
        if let Some(text) = chunk_text(content) {
            self.summary.push_str(&text);
        }
    }

    fn activity(&self) -> AgentActivity {
        AgentActivity {
            status: Some(self.status),
            kind: AgentActivityKind::ContextCompaction {
                summary: self.summary.clone(),
                error: self.error.clone(),
            },
        }
    }
}

fn compaction_status(status: CompactionStatus) -> ActivityStatus {
    match status {
        CompactionStatus::InProgress => ActivityStatus::Running,
        CompactionStatus::Completed => ActivityStatus::Completed,
        CompactionStatus::Failed => ActivityStatus::Failed,
        CompactionStatus::Cancelled => ActivityStatus::Cancelled,
        _ => ActivityStatus::Running,
    }
}

fn content_blocks_text(blocks: &[ContentBlock]) -> String {
    blocks.iter().filter_map(chunk_text).collect()
}

fn compaction_item_id(compaction_id: &CompactionId) -> TranscriptMessageId {
    TranscriptMessageId::from(format!("compaction:{compaction_id}"))
}

/// Tracks stateful ACP session updates across both history replay and live turns.
#[derive(Default)]
pub(crate) struct UpdateReducer {
    run_id: Option<u64>,
    tool_calls: HashMap<ToolCallId, ToolCallState>,
    compactions: HashMap<CompactionId, CompactionState>,
    pub(crate) context_usage: Option<ContextUsage>,
    /// Title the agent reported while replaying history.
    pub(crate) title: Option<String>,
    hidden_tool_call_id_prefixes: Vec<String>,
    next_user_id: u64,
    next_assistant_id: u64,
    next_thought_id: u64,
    open_user_id: Option<TranscriptMessageId>,
    open_assistant_id: Option<TranscriptMessageId>,
    open_thought: Option<ThoughtState>,
    showing_notice: bool,
}

impl UpdateReducer {
    pub(crate) fn hide_tool_call_id_prefix(&mut self, prefix: String) {
        self.hidden_tool_call_id_prefixes.push(prefix);
    }

    fn is_tool_call_hidden(&self, id: &ToolCallId) -> bool {
        self.hidden_tool_call_id_prefixes
            .iter()
            .any(|prefix| id.0.starts_with(prefix))
    }

    fn closes_open_thought(&self, update: &SessionUpdate) -> bool {
        match update {
            SessionUpdate::UserMessageChunk(_)
            | SessionUpdate::AgentMessageChunk(_)
            | SessionUpdate::CompactionUpdate(_)
            | SessionUpdate::CompactionSummaryChunk(_) => true,
            SessionUpdate::ToolCall(tool_call) => {
                !self.is_tool_call_hidden(&tool_call.tool_call_id)
            }
            SessionUpdate::ToolCallUpdate(update) => {
                !self.is_tool_call_hidden(&update.tool_call_id)
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_live_run(run_id: u64) -> Self {
        Self {
            run_id: Some(run_id),
            ..Self::default()
        }
    }

    pub(crate) fn begin_run(&mut self, run_id: u64) {
        self.run_id = Some(run_id);
        self.open_user_id = None;
        self.open_assistant_id = None;
        self.open_thought = None;
        self.showing_notice = false;
    }

    /// Ends the current update stream and returns the events that close it, such as
    /// finishing a thought block that is still streaming.
    pub(crate) fn finish_run(&mut self) -> Vec<RunEvent> {
        self.open_user_id = None;
        self.open_assistant_id = None;
        self.showing_notice = false;
        self.open_thought
            .take()
            .map(|thought| thought.event(ActivityStatus::Completed))
            .into_iter()
            .collect()
    }

    /// Closes a replayed thought block that the history ended without completing.
    pub(crate) fn finish_replay(&mut self, messages: &mut Vec<ThreadMessage>) {
        if let Some(thought) = self.open_thought.take() {
            upsert_message(messages, thought.message(ActivityStatus::Completed));
        }
    }

    /// Appends streamed reasoning to the open thought block, opening one when the
    /// previous block already finished. Chunks without text are ignored.
    fn append_thought(&mut self, chunk: ContentChunk) -> Option<&ThoughtState> {
        let delta = chunk_text(&chunk.content)?;
        if delta.is_empty() {
            return None;
        }
        if self.open_thought.is_none() {
            self.next_thought_id += 1;
            let item_id = match self.run_id {
                Some(run_id) => TranscriptMessageId::from(format!(
                    "live-{run_id}-thought-{}",
                    self.next_thought_id
                )),
                None => TranscriptMessageId::from(format!("thought-{}", self.next_thought_id)),
            };
            self.open_thought = Some(ThoughtState {
                item_id,
                text: String::new(),
            });
        }
        let thought = self.open_thought.as_mut()?;
        thought.text.push_str(&delta);
        Some(thought)
    }

    pub(crate) fn tool_call(&self, id: &ToolCallId) -> Option<&ToolCall> {
        self.tool_calls.get(id).map(|state| &state.tool_call)
    }

    /// Applies an ACP `SessionUpdate` during live prompt execution and returns `RunEvent`s.
    pub(crate) fn apply_live(&mut self, update: SessionUpdate) -> Vec<RunEvent> {
        let mut events = Vec::new();
        let is_notice = matches!(update, SessionUpdate::Notice(_));
        if !is_notice && std::mem::take(&mut self.showing_notice) {
            events.push(RunEvent::Status(AgentStatus::Working));
        }
        if self.closes_open_thought(&update)
            && let Some(thought) = self.open_thought.take()
        {
            events.push(thought.event(ActivityStatus::Completed));
        }

        match update {
            SessionUpdate::AgentThoughtChunk(chunk) => {
                self.open_user_id = None;
                if let Some(thought) = self.append_thought(chunk) {
                    events.push(thought.event(ActivityStatus::Running));
                    self.open_assistant_id = None;
                }
            }
            SessionUpdate::AgentMessageChunk(chunk) => {
                self.open_user_id = None;
                if let Some(delta) = chunk_text(&chunk.content)
                    && !delta.is_empty()
                {
                    let item_id = self.assistant_item_id(chunk.message_id.as_ref());
                    events.push(RunEvent::AssistantTextDelta { item_id, delta });
                }
            }
            SessionUpdate::ToolCall(tool_call) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                if !self.is_tool_call_hidden(&tool_call.tool_call_id) {
                    events.extend(self.insert_tool_call(tool_call).live_events());
                }
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                if !self.is_tool_call_hidden(&update.tool_call_id) {
                    events.extend(self.upsert_tool_call_update(update).live_events());
                }
            }
            SessionUpdate::CompactionUpdate(update) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                let compaction_id = update.compaction_id.clone();
                let activity = self.upsert_compaction_update(update).activity();
                events.push(RunEvent::Activity {
                    item_id: compaction_item_id(&compaction_id),
                    activity,
                });
            }
            SessionUpdate::CompactionSummaryChunk(chunk) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                let compaction_id = chunk.compaction_id.clone();
                let activity = self.append_compaction_chunk(chunk).activity();
                events.push(RunEvent::Activity {
                    item_id: compaction_item_id(&compaction_id),
                    activity,
                });
            }
            SessionUpdate::UsageUpdate(usage) => {
                events.push(RunEvent::ContextUsageUpdate(ContextUsage {
                    used: usage.used,
                    size: usage.size,
                    cost: usage.cost.map(|cost| ContextCost {
                        amount: cost.amount,
                        currency: cost.currency,
                    }),
                }));
            }
            SessionUpdate::SessionInfoUpdate(info) => match info.title {
                MaybeUndefined::Value(title) => {
                    let title = title.trim();
                    events.push(RunEvent::ThreadTitleChanged(
                        (!title.is_empty()).then(|| title.to_owned()),
                    ));
                }
                MaybeUndefined::Null => events.push(RunEvent::ThreadTitleChanged(None)),
                MaybeUndefined::Undefined => {}
            },
            SessionUpdate::Notice(notice) => {
                let text = format_notice(&notice);
                match notice.severity {
                    NoticeSeverity::Error => events.push(RunEvent::Diagnostic(text)),
                    _ => {
                        self.showing_notice = true;
                        events.push(RunEvent::Status(AgentStatus::Custom {
                            text,
                            show_spinner: true,
                        }));
                    }
                }
            }
            _ => {}
        }

        events
    }

    /// Applies an ACP `SessionUpdate` during `session/load` history replay.
    pub(crate) fn apply_replay(
        &mut self,
        update: SessionUpdate,
        messages: &mut Vec<ThreadMessage>,
    ) {
        if self.closes_open_thought(&update)
            && let Some(thought) = self.open_thought.take()
        {
            upsert_message(messages, thought.message(ActivityStatus::Completed));
        }

        match update {
            SessionUpdate::UserMessageChunk(chunk) => {
                self.open_assistant_id = None;
                let item_id = self.user_item_id(chunk.message_id.as_ref());
                push_user_chunk(messages, item_id, chunk);
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                self.open_user_id = None;
                if let Some(thought) = self.append_thought(chunk) {
                    upsert_message(messages, thought.message(ActivityStatus::Running));
                    self.open_assistant_id = None;
                }
            }
            SessionUpdate::AgentMessageChunk(chunk) => {
                self.open_user_id = None;
                if let Some(text) = chunk_text(&chunk.content)
                    && !text.is_empty()
                {
                    let item_id = self.assistant_item_id(chunk.message_id.as_ref());
                    push_assistant_chunk(messages, item_id, text);
                }
            }
            SessionUpdate::ToolCall(tool_call) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                if !self.is_tool_call_hidden(&tool_call.tool_call_id) {
                    self.insert_tool_call(tool_call).replay_messages(messages);
                }
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                if !self.is_tool_call_hidden(&update.tool_call_id) {
                    self.upsert_tool_call_update(update)
                        .replay_messages(messages);
                }
            }
            SessionUpdate::CompactionUpdate(update) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                let compaction_id = update.compaction_id.clone();
                let activity = self.upsert_compaction_update(update).activity();
                upsert_message(
                    messages,
                    ThreadMessage {
                        id: compaction_item_id(&compaction_id),
                        content: ThreadMessageContent::Activity(activity),
                    },
                );
            }
            SessionUpdate::CompactionSummaryChunk(chunk) => {
                self.open_user_id = None;
                self.open_assistant_id = None;
                let compaction_id = chunk.compaction_id.clone();
                let activity = self.append_compaction_chunk(chunk).activity();
                upsert_message(
                    messages,
                    ThreadMessage {
                        id: compaction_item_id(&compaction_id),
                        content: ThreadMessageContent::Activity(activity),
                    },
                );
            }
            SessionUpdate::UsageUpdate(usage) => {
                self.context_usage = Some(ContextUsage {
                    used: usage.used,
                    size: usage.size,
                    cost: usage.cost.map(|cost| ContextCost {
                        amount: cost.amount,
                        currency: cost.currency,
                    }),
                });
            }
            SessionUpdate::SessionInfoUpdate(info) => match info.title {
                MaybeUndefined::Value(title) => {
                    let title = title.trim();
                    self.title = (!title.is_empty()).then(|| title.to_owned());
                }
                MaybeUndefined::Null => self.title = None,
                MaybeUndefined::Undefined => {}
            },
            _ => {}
        }
    }

    fn user_item_id(
        &mut self,
        message_id: Option<&agent_client_protocol::v1::schema::MessageId>,
    ) -> TranscriptMessageId {
        if let Some(id) = message_id {
            let item_id = TranscriptMessageId::from(format!("user:{id}"));
            self.open_user_id = Some(item_id.clone());
            return item_id;
        }
        if let Some(open) = &self.open_user_id {
            return open.clone();
        }
        self.next_user_id += 1;
        let item_id = TranscriptMessageId::from(format!("user-{}", self.next_user_id));
        self.open_user_id = Some(item_id.clone());
        item_id
    }

    fn assistant_item_id(
        &mut self,
        message_id: Option<&agent_client_protocol::v1::schema::MessageId>,
    ) -> TranscriptMessageId {
        if let Some(id) = message_id {
            let item_id = TranscriptMessageId::from(id.to_string());
            self.open_assistant_id = Some(item_id.clone());
            return item_id;
        }
        if let Some(open) = &self.open_assistant_id {
            return open.clone();
        }
        self.next_assistant_id += 1;
        let item_id = match self.run_id {
            Some(run_id) => TranscriptMessageId::from(format!(
                "live-{run_id}-assistant-{}",
                self.next_assistant_id
            )),
            None => TranscriptMessageId::from(format!("assistant-{}", self.next_assistant_id)),
        };
        self.open_assistant_id = Some(item_id.clone());
        item_id
    }

    fn insert_tool_call(&mut self, tool_call: ToolCall) -> &mut ToolCallState {
        use std::collections::hash_map::Entry;

        let state = ToolCallState::from_tool_call(tool_call);
        match self.tool_calls.entry(state.tool_call.tool_call_id.clone()) {
            Entry::Vacant(entry) => entry.insert(state),
            Entry::Occupied(entry) => {
                let previous = entry.into_mut();
                previous.tool_call = state.tool_call;
                previous.terminal_meta = state.terminal_meta;
                previous
            }
        }
    }

    fn upsert_tool_call_update(&mut self, update: ToolCallUpdate) -> &mut ToolCallState {
        let id = update.tool_call_id.clone();
        let entry = self.tool_calls.entry(id.clone()).or_insert_with(|| {
            let title = update
                .fields
                .title
                .clone()
                .or_else(|| update.fields.name.clone())
                .unwrap_or_else(|| "Tool".to_owned());
            ToolCallState::from_tool_call(ToolCall::new(id, title))
        });
        entry.apply_update(update);
        entry
    }

    fn upsert_compaction_update(&mut self, update: CompactionUpdate) -> &mut CompactionState {
        use std::collections::hash_map::Entry;

        let id = update.compaction_id.clone();
        match self.compactions.entry(id) {
            Entry::Vacant(entry) => entry.insert(CompactionState::from_update(update)),
            Entry::Occupied(entry) => {
                let state = entry.into_mut();
                state.status = compaction_status(update.status);
                state.apply_patch(update.summary, update.error);
                state
            }
        }
    }

    fn append_compaction_chunk(&mut self, chunk: CompactionSummaryChunk) -> &mut CompactionState {
        let state = self
            .compactions
            .entry(chunk.compaction_id)
            .or_insert_with(|| CompactionState {
                status: ActivityStatus::Running,
                summary: String::new(),
                error: None,
            });
        state.append_summary_chunk(&chunk.content);
        state
    }
}

fn push_user_chunk(
    messages: &mut Vec<ThreadMessage>,
    item_id: TranscriptMessageId,
    chunk: ContentChunk,
) {
    let mut text = chunk_text(&chunk.content).unwrap_or_default();
    let mut image = chunk_image(&chunk.content);
    if image.is_none()
        && let Some(restored) = image_from_data_link(&text)
    {
        image = Some(restored);
        text.clear();
    }
    if text.is_empty() && image.is_none() {
        return;
    }

    if let Some(existing) = messages.iter_mut().find(|message| message.id == item_id)
        && let ThreadMessageContent::User {
            text: existing_text,
            images,
        } = &mut existing.content
    {
        existing_text.push_str(&text);
        if let Some(image) = image {
            images.push(image);
        }
        return;
    }

    let mut images = Vec::new();
    if let Some(image) = image {
        images.push(image);
    }
    messages.push(ThreadMessage {
        id: item_id,
        content: ThreadMessageContent::User { text, images },
    });
}

fn push_assistant_chunk(
    messages: &mut Vec<ThreadMessage>,
    item_id: TranscriptMessageId,
    delta: String,
) {
    if let Some(existing) = messages.iter_mut().find(|message| message.id == item_id)
        && let ThreadMessageContent::Assistant { text } = &mut existing.content
    {
        text.push_str(&delta);
        return;
    }

    messages.push(ThreadMessage {
        id: item_id,
        content: ThreadMessageContent::Assistant { text: delta },
    });
}

fn upsert_message(messages: &mut Vec<ThreadMessage>, message: ThreadMessage) {
    if let Some(existing) = messages.iter_mut().find(|item| item.id == message.id) {
        *existing = message;
    } else {
        messages.push(message);
    }
}

fn chunk_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::ResourceLink(link) => Some(link.uri.clone()),
        ContentBlock::Resource(embedded) => match &embedded.resource {
            EmbeddedResourceResource::TextResourceContents(text) => Some(text.text.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn chunk_image(block: &ContentBlock) -> Option<PromptImage> {
    let ContentBlock::Image(image) = block else {
        return None;
    };
    let data = BASE64_STANDARD.decode(&image.data).ok()?;
    Some(PromptImage {
        mime_type: image.mime_type.clone(),
        data: data.into(),
    })
}

/// Decodes a prompt image that an agent replayed as a markdown link to a `data:` URL.
///
/// Agents that persist prompt images as URLs (Codex writes them as `data:` URLs) have no
/// file to link back to, so history replay sends `[@image](data:image/png;base64,...)` as
/// text instead of an `image` content block. The image is restored here so reopened
/// threads match the transcript of the turn that sent it.
fn image_from_data_link(text: &str) -> Option<PromptImage> {
    let destination = text.trim().strip_prefix("[@image](")?.strip_suffix(')')?;
    let (header, data) = destination.split_once(";base64,")?;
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

fn format_notice(notice: &Notice) -> String {
    match notice.description.as_deref().map(str::trim) {
        Some(description) if !description.is_empty() => {
            format!("{}: {description}", notice.title)
        }
        _ => notice.title.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        Diff, ImageContent, SessionInfoUpdate, TextContent, ToolCallContent, ToolCallStatus,
        ToolCallUpdateFields, ToolKind, UsageUpdate,
    };
    use serde_json::json;
    use t2code_harness::{ActivityStatus, AgentActivityKind};

    #[test]
    fn replaces_initial_tool_activity_when_completion_adds_diffs() {
        let started = SessionUpdate::ToolCall(
            ToolCall::new("edit-1", "Edit files")
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::InProgress),
        );
        let completed = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "edit-1",
            ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![ToolCallContent::Diff(Diff::new(
                    "src/lib.rs",
                    "new\n",
                ))]),
        ));

        let mut live = UpdateReducer::for_live_run(1);
        assert!(matches!(
            live.apply_live(started.clone()).as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "edit-1" && activity.status == Some(ActivityStatus::Running)
        ));
        live.finish_run();
        assert!(matches!(
            live.apply_live(completed.clone()).as_slice(),
            [RunEvent::Activity { item_id, activity }, RunEvent::ActivityRemoved { item_id: removed }]
                if item_id.as_str() == "edit-1:file:src/lib.rs"
                    && activity.status == Some(ActivityStatus::Completed)
                    && removed.as_str() == "edit-1"
        ));

        let mut replay = UpdateReducer::default();
        let mut messages = Vec::new();
        replay.apply_replay(started, &mut messages);
        replay.apply_replay(completed, &mut messages);
        assert!(matches!(
            messages.as_slice(),
            [ThreadMessage { id, content: ThreadMessageContent::Activity(activity) }]
                if id.as_str() == "edit-1:file:src/lib.rs"
                    && activity.status == Some(ActivityStatus::Completed)
        ));
    }

    #[test]
    fn hides_codex_guardian_review_tool_calls_from_live_and_replayed_transcripts() {
        let started = SessionUpdate::ToolCall(
            ToolCall::new("guardian_assessment:review-1", "Guardian Review")
                .kind(ToolKind::Think)
                .status(ToolCallStatus::InProgress),
        );
        let completed = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "guardian_assessment:review-1",
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        ));

        let mut live = UpdateReducer::for_live_run(1);
        live.hide_tool_call_id_prefix("guardian_assessment:".to_owned());
        assert!(live.apply_live(started.clone()).is_empty());
        assert!(live.apply_live(completed.clone()).is_empty());

        let mut replay = UpdateReducer::default();
        replay.hide_tool_call_id_prefix("guardian_assessment:".to_owned());
        let mut messages = Vec::new();
        replay.apply_replay(started, &mut messages);
        replay.apply_replay(completed, &mut messages);
        assert!(messages.is_empty());
    }

    #[test]
    fn groups_streamed_chunks_and_starts_new_message_after_tool_calls() {
        let mut reducer = UpdateReducer::default();
        let mut replay = Vec::new();

        for update in [
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Check "),
            ))),
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("this"),
            ))),
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Image(
                ImageContent::new("aW1hZ2U=", "image/png"),
            ))),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Running "),
            ))),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("tests."),
            ))),
            SessionUpdate::ToolCall(
                ToolCall::new("cmd-1", "Run cargo test")
                    .kind(ToolKind::Execute)
                    .status(ToolCallStatus::InProgress)
                    .raw_input(json!({"command": "cargo test"})),
            ),
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "cmd-1",
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::Completed)
                    .raw_output(json!({"output": "all passed", "exitCode": 0})),
            )),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Done!"),
            ))),
        ] {
            reducer.apply_replay(update, &mut replay);
        }

        assert_eq!(replay.len(), 4);
        assert_eq!(
            replay[0].content,
            ThreadMessageContent::User {
                text: "Check this".to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: b"image".to_vec().into(),
                }],
            }
        );
        assert_eq!(
            replay[1].content,
            ThreadMessageContent::Assistant {
                text: "Running tests.".to_owned(),
            }
        );
        assert!(matches!(
            &replay[2].content,
            ThreadMessageContent::Activity(activity)
                if activity.status == Some(ActivityStatus::Completed)
                    && matches!(
                        &activity.kind,
                        AgentActivityKind::CommandExecution {
                            command,
                            output: Some(output),
                            exit_code: Some(0),
                            ..
                        } if command == "cargo test" && output == "all passed"
                    )
        ));
        assert_eq!(
            replay[3].content,
            ThreadMessageContent::Assistant {
                text: "Done!".to_owned(),
            }
        );
        assert_ne!(replay[1].id, replay[3].id);
    }

    #[test]
    fn session_info_update_reports_the_agent_title() {
        let mut reducer = UpdateReducer::default();

        let titled = reducer.apply_live(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().title("Fix the flaky test"),
        ));
        assert!(matches!(
            titled.as_slice(),
            [RunEvent::ThreadTitleChanged(Some(title))] if title == "Fix the flaky test"
        ));

        let timestamp_only = reducer.apply_live(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().updated_at("2026-01-01T00:00:00Z"),
        ));
        assert!(timestamp_only.is_empty());

        let cleared = reducer.apply_live(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().title(None),
        ));
        assert!(matches!(
            cleared.as_slice(),
            [RunEvent::ThreadTitleChanged(None)]
        ));
    }

    #[test]
    fn replayed_session_info_update_reports_the_agent_title() {
        let mut reducer = UpdateReducer::default();
        let mut messages = Vec::new();
        reducer.apply_replay(
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title("Renamed session")),
            &mut messages,
        );
        assert_eq!(reducer.title.as_deref(), Some("Renamed session"));
        assert!(messages.is_empty());
    }

    #[test]
    fn replayed_session_info_update_clears_title_on_null_and_preserves_on_undefined() {
        let mut reducer = UpdateReducer::default();
        let mut messages = Vec::new();

        reducer.apply_replay(
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title("Renamed session")),
            &mut messages,
        );
        assert_eq!(reducer.title.as_deref(), Some("Renamed session"));

        reducer.apply_replay(
            SessionUpdate::SessionInfoUpdate(
                SessionInfoUpdate::new().updated_at("2026-01-01T00:00:00Z"),
            ),
            &mut messages,
        );
        assert_eq!(reducer.title.as_deref(), Some("Renamed session"));

        reducer.apply_replay(
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(None)),
            &mut messages,
        );
        assert_eq!(reducer.title, None);
        assert!(messages.is_empty());
    }

    #[test]
    fn replayed_session_info_update_clears_title_on_whitespace() {
        let mut reducer = UpdateReducer::default();
        let mut messages = Vec::new();

        reducer.apply_replay(
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title("Renamed session")),
            &mut messages,
        );
        assert_eq!(reducer.title.as_deref(), Some("Renamed session"));

        reducer.apply_replay(
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title("   ")),
            &mut messages,
        );
        assert_eq!(reducer.title, None);
        assert!(messages.is_empty());
    }

    #[test]
    fn restores_images_that_agents_replay_as_data_url_links() {
        let mut reducer = UpdateReducer::default();
        let mut replay = Vec::new();
        for update in [
            SessionUpdate::UserMessageChunk(
                ContentChunk::new(ContentBlock::Text(TextContent::new("Look at this")))
                    .message_id("m1"),
            ),
            SessionUpdate::UserMessageChunk(
                ContentChunk::new(ContentBlock::Text(TextContent::new(
                    "[@image](data:image/png;base64,aW1hZ2U=)",
                )))
                .message_id("m1"),
            ),
        ] {
            reducer.apply_replay(update, &mut replay);
        }

        assert_eq!(replay.len(), 1);
        assert_eq!(
            replay[0].content,
            ThreadMessageContent::User {
                text: "Look at this".to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: b"image".to_vec().into(),
                }],
            }
        );
    }

    #[test]
    fn restores_images_that_are_replayed_without_a_text_chunk() {
        let mut reducer = UpdateReducer::default();
        let mut replay = Vec::new();
        reducer.apply_replay(
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("[@image](data:image/jpeg;base64,aW1hZ2U=)"),
            ))),
            &mut replay,
        );

        assert_eq!(
            replay[0].content,
            ThreadMessageContent::User {
                text: String::new(),
                images: vec![PromptImage {
                    mime_type: "image/jpeg".to_owned(),
                    data: b"image".to_vec().into(),
                }],
            }
        );
    }

    #[test]
    fn keeps_data_url_links_as_text_when_they_are_not_images() {
        for text in [
            "See [@image](data:image/png;base64,not base64!)",
            "[@image](https://example.com/cat.png)",
            "docs [@image](data:image/png;base64,aW1hZ2U=)",
            "[@audio](data:audio/wav;base64,aW1hZ2U=)",
        ] {
            let mut reducer = UpdateReducer::default();
            let mut replay = Vec::new();
            reducer.apply_replay(
                SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(text),
                ))),
                &mut replay,
            );

            assert_eq!(
                replay[0].content,
                ThreadMessageContent::User {
                    text: text.to_owned(),
                    images: Vec::new(),
                }
            );
        }
    }

    #[test]
    fn live_notices_report_status_and_recover_on_next_update() {
        let mut reducer = UpdateReducer::default();
        let notice = reducer.apply_live(SessionUpdate::Notice(
            Notice::new(NoticeSeverity::Warning, "Reconnecting").description("Attempt 1/3"),
        ));
        assert!(matches!(
            notice.as_slice(),
            [RunEvent::Status(AgentStatus::Custom { text, show_spinner: true })]
                if text == "Reconnecting: Attempt 1/3"
        ));

        let resumed = reducer.apply_live(SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new("ok"))).message_id("m1"),
        ));
        assert!(matches!(
            resumed.as_slice(),
            [
                RunEvent::Status(AgentStatus::Working),
                RunEvent::AssistantTextDelta { item_id, delta }
            ] if item_id.as_str() == "m1" && delta == "ok"
        ));
    }

    #[test]
    fn accumulates_terminal_output_deltas_and_exit_code_from_tool_call_meta() {
        let mut reducer = UpdateReducer::default();
        let start = reducer.apply_live(SessionUpdate::ToolCall(
            ToolCall::new("exec-1", "echo hi")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress)
                .raw_input(json!({"command": "echo hi"})),
        ));
        assert_eq!(start.len(), 1);

        let delta1: agent_client_protocol::v1::schema::Meta = serde_json::from_value(json!({
            "terminal_output_delta": {"data": "line 1\n", "terminal_id": "exec-1"}
        }))
        .unwrap();
        let mid = reducer.apply_live(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new("exec-1", ToolCallUpdateFields::new()).meta(delta1),
        ));
        assert!(matches!(
            mid.as_slice(),
            [RunEvent::Activity { activity, .. }]
                if matches!(
                    &activity.kind,
                    AgentActivityKind::CommandExecution {
                        output: Some(output),
                        exit_code: None,
                        ..
                    } if output == "line 1\n"
                )
        ));

        let delta2: agent_client_protocol::v1::schema::Meta = serde_json::from_value(json!({
            "terminal_output_delta": {"data": "line 2\n", "terminal_id": "exec-1"},
            "terminal_exit": {"exit_code": 0, "signal": null, "terminal_id": "exec-1"}
        }))
        .unwrap();
        let done = reducer.apply_live(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(
                "exec-1",
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )
            .meta(delta2),
        ));
        assert!(matches!(
            done.as_slice(),
            [RunEvent::Activity { activity, .. }]
                if activity.status == Some(ActivityStatus::Completed)
                    && matches!(
                        &activity.kind,
                        AgentActivityKind::CommandExecution {
                            command,
                            output: Some(output),
                            exit_code: Some(0),
                            ..
                        } if command == "echo hi" && output == "line 1\nline 2\n"
                    )
        ));
    }

    #[test]
    fn streams_thought_chunks_into_one_activity_per_block() {
        let mut live = UpdateReducer::for_live_run(7);
        let first = live.apply_live(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("Check the ")),
        )));
        assert!(matches!(
            first.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "live-7-thought-1"
                    && activity.status == Some(ActivityStatus::Running)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Check the ")
        ));

        let second = live.apply_live(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("reducer.")),
        )));
        assert!(matches!(
            second.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "live-7-thought-1"
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Check the reducer.")
        ));

        let completed = live.apply_live(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("Done")),
        )));
        assert!(matches!(
            completed.as_slice(),
            [
                RunEvent::Activity {
                    item_id,
                    activity
                },
                RunEvent::AssistantTextDelta { .. }
            ] if item_id.as_str() == "live-7-thought-1"
                && activity.status == Some(ActivityStatus::Completed)
                && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Check the reducer.")
        ));

        let reopened = live.apply_live(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("Another thought")),
        )));
        assert!(matches!(
            reopened.as_slice(),
            [RunEvent::Activity { item_id, .. }] if item_id.as_str() == "live-7-thought-2"
        ));
    }

    #[test]
    fn finishing_a_run_completes_the_open_thought() {
        let mut live = UpdateReducer::for_live_run(3);
        live.apply_live(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("Half-formed")),
        )));
        assert!(matches!(
            live.finish_run().as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "live-3-thought-1"
                    && activity.status == Some(ActivityStatus::Completed)
        ));
        assert!(live.finish_run().is_empty());
    }

    #[test]
    fn replays_thought_chunks_as_a_completed_activity() {
        let mut reducer = UpdateReducer::default();
        let mut messages = Vec::new();
        for text in ["Look at ", "the diff."] {
            reducer.apply_replay(
                SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(text),
                ))),
                &mut messages,
            );
        }
        reducer.finish_replay(&mut messages);

        assert!(matches!(
            messages.as_slice(),
            [ThreadMessage { id, content: ThreadMessageContent::Activity(activity) }]
                if id.as_str() == "thought-1"
                    && activity.status == Some(ActivityStatus::Completed)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Look at the diff.")
        ));
    }

    #[test]
    fn replays_thought_chunks_before_the_next_message() {
        let mut reducer = UpdateReducer::default();
        let mut messages = Vec::new();
        reducer.apply_replay(
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Read the file"),
            ))),
            &mut messages,
        );
        reducer.apply_replay(
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("All good."),
            ))),
            &mut messages,
        );

        assert!(matches!(
            messages.as_slice(),
            [
                ThreadMessage { id, content: ThreadMessageContent::Activity(activity) },
                ThreadMessage { content: ThreadMessageContent::Assistant { text }, .. }
            ] if id.as_str() == "thought-1"
                && activity.status == Some(ActivityStatus::Completed)
                && text == "All good."
        ));
    }

    #[test]
    fn live_runs_assign_distinct_synthetic_assistant_ids() {
        let mut replay_reducer = UpdateReducer::default();
        let mut replayed = Vec::new();
        replay_reducer.apply_replay(
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("from history"),
            ))),
            &mut replayed,
        );

        let mut first_run = UpdateReducer::for_live_run(1);
        let first_events = first_run.apply_live(SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new("first reply"))),
        ));
        let mut second_run = UpdateReducer::for_live_run(2);
        let second_events = second_run.apply_live(SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new("second reply"))),
        ));

        let first_id = match first_events.as_slice() {
            [RunEvent::AssistantTextDelta { item_id, .. }] => item_id.clone(),
            other => panic!("unexpected first run events: {other:?}"),
        };
        let second_id = match second_events.as_slice() {
            [RunEvent::AssistantTextDelta { item_id, .. }] => item_id.clone(),
            other => panic!("unexpected second run events: {other:?}"),
        };

        assert_ne!(replayed[0].id, first_id);
        assert_ne!(replayed[0].id, second_id);
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn live_metadata_and_hidden_tool_calls_preserve_open_thought() {
        let mut live = UpdateReducer::for_live_run(1);
        live.hide_tool_call_id_prefix("guardian_assessment:".to_owned());

        let first = live.apply_live(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("First ")),
        )));
        assert!(matches!(
            first.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "live-1-thought-1"
                    && activity.status == Some(ActivityStatus::Running)
        ));

        let usage = live.apply_live(SessionUpdate::UsageUpdate(UsageUpdate::new(100, 1000)));
        assert!(matches!(
            usage.as_slice(),
            [RunEvent::ContextUsageUpdate(_)]
        ));

        let info = live.apply_live(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().title("Thread title"),
        ));
        assert!(matches!(
            info.as_slice(),
            [RunEvent::ThreadTitleChanged(Some(title))] if title == "Thread title"
        ));

        assert!(
            live.apply_live(SessionUpdate::ToolCall(
                ToolCall::new("guardian_assessment:review-1", "Guardian Review")
                    .kind(ToolKind::Think)
                    .status(ToolCallStatus::InProgress),
            ))
            .is_empty()
        );
        assert!(
            live.apply_live(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "guardian_assessment:review-1",
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )))
            .is_empty()
        );

        let notice = live.apply_live(SessionUpdate::Notice(Notice::new(
            NoticeSeverity::Warning,
            "Slow response",
        )));
        assert!(matches!(
            notice.as_slice(),
            [RunEvent::Status(AgentStatus::Custom { .. })]
        ));

        let second = live.apply_live(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("second.")),
        )));
        assert!(matches!(
            second.as_slice(),
            [
                RunEvent::Status(AgentStatus::Working),
                RunEvent::Activity { item_id, activity }
            ] if item_id.as_str() == "live-1-thought-1"
                && activity.status == Some(ActivityStatus::Running)
                && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "First second.")
        ));

        let finished = live.finish_run();
        assert!(matches!(
            finished.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "live-1-thought-1"
                    && activity.status == Some(ActivityStatus::Completed)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "First second.")
        ));
    }

    #[test]
    fn replayed_metadata_and_hidden_tool_calls_preserve_open_thought() {
        let mut replay = UpdateReducer::default();
        replay.hide_tool_call_id_prefix("guardian_assessment:".to_owned());
        let mut messages = Vec::new();

        for update in [
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("First "),
            ))),
            SessionUpdate::UsageUpdate(UsageUpdate::new(100, 1000)),
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title("Thread title")),
            SessionUpdate::Notice(Notice::new(NoticeSeverity::Info, "Info notice")),
            SessionUpdate::ToolCall(
                ToolCall::new("guardian_assessment:review-1", "Guardian Review")
                    .kind(ToolKind::Think)
                    .status(ToolCallStatus::InProgress),
            ),
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "guardian_assessment:review-1",
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )),
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("second."),
            ))),
        ] {
            replay.apply_replay(update, &mut messages);
        }
        replay.finish_replay(&mut messages);

        assert_eq!(replay.title.as_deref(), Some("Thread title"));
        assert!(replay.context_usage.is_some());
        assert!(matches!(
            messages.as_slice(),
            [ThreadMessage { id, content: ThreadMessageContent::Activity(activity) }]
                if id.as_str() == "thought-1"
                    && activity.status == Some(ActivityStatus::Completed)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "First second.")
        ));
    }

    #[test]
    fn thought_chunks_start_a_new_assistant_message_after_the_thought_block() {
        let updates = [
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("First reply."),
            ))),
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Thinking..."),
            ))),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Second reply."),
            ))),
        ];

        let mut live = UpdateReducer::for_live_run(1);
        let first_events = live.apply_live(updates[0].clone());
        let first_id = match first_events.as_slice() {
            [RunEvent::AssistantTextDelta { item_id, delta }] if delta == "First reply." => {
                item_id.clone()
            }
            other => panic!("unexpected first assistant events: {other:?}"),
        };

        let thought_events = live.apply_live(updates[1].clone());
        assert!(matches!(
            thought_events.as_slice(),
            [RunEvent::Activity { item_id, activity }]
                if item_id.as_str() == "live-1-thought-1"
                    && activity.status == Some(ActivityStatus::Running)
                    && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Thinking...")
        ));

        let second_events = live.apply_live(updates[2].clone());
        let second_id = match second_events.as_slice() {
            [
                RunEvent::Activity {
                    item_id: thought_id,
                    activity,
                },
                RunEvent::AssistantTextDelta { item_id, delta },
            ] if thought_id.as_str() == "live-1-thought-1"
                && activity.status == Some(ActivityStatus::Completed)
                && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Thinking...")
                && delta == "Second reply." =>
            {
                item_id.clone()
            }
            other => panic!("unexpected second assistant events: {other:?}"),
        };
        assert_ne!(first_id, second_id);

        let mut replay = UpdateReducer::default();
        let mut messages = Vec::new();
        for update in updates {
            replay.apply_replay(update, &mut messages);
        }

        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::Assistant {
                text: "First reply.".to_owned(),
            }
        );
        assert!(matches!(
            &messages[1],
            ThreadMessage {
                id,
                content: ThreadMessageContent::Activity(activity),
            } if id.as_str() == "thought-1"
                && activity.status == Some(ActivityStatus::Completed)
                && matches!(&activity.kind, AgentActivityKind::Thinking { text } if text == "Thinking...")
        ));
        assert_eq!(
            messages[2].content,
            ThreadMessageContent::Assistant {
                text: "Second reply.".to_owned(),
            }
        );
        assert_ne!(messages[0].id, messages[2].id);
    }

    #[test]
    fn empty_thought_chunk_does_not_split_open_assistant_message() {
        let updates = [
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("Hello "),
            ))),
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(""),
            ))),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new("world."),
            ))),
        ];

        let mut live = UpdateReducer::for_live_run(1);
        let first_events = live.apply_live(updates[0].clone());
        let first_id = match first_events.as_slice() {
            [RunEvent::AssistantTextDelta { item_id, delta }] if delta == "Hello " => {
                item_id.clone()
            }
            other => panic!("unexpected first assistant events: {other:?}"),
        };
        assert!(live.apply_live(updates[1].clone()).is_empty());
        let second_events = live.apply_live(updates[2].clone());
        assert!(matches!(
            second_events.as_slice(),
            [RunEvent::AssistantTextDelta { item_id, delta }]
                if *item_id == first_id && delta == "world."
        ));

        let mut replay = UpdateReducer::default();
        let mut messages = Vec::new();
        for update in updates {
            replay.apply_replay(update, &mut messages);
        }

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::Assistant {
                text: "Hello world.".to_owned(),
            }
        );
    }
}
