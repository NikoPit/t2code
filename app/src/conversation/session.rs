use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

use t2code_harness::{
    ActivityStatus, AgentStatus, ApprovalDecision, ApprovalRequest, ContextUsage,
    ElicitationAction, ElicitationRequest, Harness, HarnessThread, LoadedThread, ModelSettings,
    PermissionMode, PromptImage, PromptInput, RunEvent, RunOutcome, SessionHandle,
    ThreadMessageContent,
};

use super::{
    PendingSteer, PromptSubmission, TranscriptContent, TranscriptEntry, TranscriptMessageId,
};

/// Backend session handle plus whether a prompt turn is running on it.
#[derive(Default)]
pub enum SessionState {
    /// No backend session.
    #[default]
    Disconnected,
    /// Session is open and no turn is running. Background tasks may still run.
    Idle(SessionHandle),
    /// A prompt turn is running.
    InTurn(SessionHandle),
}

impl SessionState {
    pub fn handle(&self) -> Option<&SessionHandle> {
        match self {
            Self::Disconnected => None,
            Self::Idle(handle) | Self::InTurn(handle) => Some(handle),
        }
    }

    pub fn handle_mut(&mut self) -> Option<&mut SessionHandle> {
        match self {
            Self::Disconnected => None,
            Self::Idle(handle) | Self::InTurn(handle) => Some(handle),
        }
    }

    pub fn is_connected(&self) -> bool {
        !matches!(self, Self::Disconnected)
    }

    /// Marks a turn as started. Does nothing when disconnected.
    pub fn enter_turn(&mut self) {
        *self = match std::mem::take(self) {
            Self::Idle(handle) => Self::InTurn(handle),
            other => other,
        };
    }

    /// Marks the running turn as finished. Does nothing unless a turn is running.
    pub fn finish_turn(&mut self) {
        *self = match std::mem::take(self) {
            Self::InTurn(handle) => Self::Idle(handle),
            other => other,
        };
    }

    /// Resets to disconnected and returns the old handle so the caller can close it.
    pub fn disconnect(&mut self) -> Option<SessionHandle> {
        match std::mem::take(self) {
            Self::Disconnected => None,
            Self::Idle(handle) | Self::InTurn(handle) => Some(handle),
        }
    }
}

pub struct ThreadSession {
    thread_id_aliases: HashSet<String>,
    pub(crate) pending_listing: bool,
    pub(crate) model_settings: ModelSettings,
    pub permission_mode: PermissionMode,
    pub current_thread: Option<HarnessThread>,
    pub transcript: Vec<TranscriptEntry>,
    pub pending_steers: Vec<PendingSteer>,
    pub session: SessionState,
    pub context_usage: Option<ContextUsage>,
    active_run_transcript_start: usize,
    running_activity_ids: HashSet<TranscriptMessageId>,
    pub status: Option<AgentStatus>,
    pub approvals: VecDeque<ApprovalRequest>,
    pub elicitations: VecDeque<ElicitationRequest>,
    next_local_entry_id: usize,
    next_steer_id: u64,
}

impl ThreadSession {
    pub(super) fn new(permission_mode: PermissionMode) -> Self {
        Self {
            thread_id_aliases: HashSet::new(),
            pending_listing: false,
            model_settings: ModelSettings::default(),
            permission_mode,
            current_thread: None,
            transcript: Vec::new(),
            pending_steers: Vec::new(),
            session: SessionState::Disconnected,
            context_usage: None,
            active_run_transcript_start: 0,
            running_activity_ids: HashSet::new(),
            status: None,
            approvals: VecDeque::new(),
            elicitations: VecDeque::new(),
            next_local_entry_id: 0,
            next_steer_id: 0,
        }
    }

    pub fn open(&mut self, mut thread: HarnessThread, loaded_thread: LoadedThread) {
        self.thread_id_aliases.insert(thread.id.clone());
        if let Some(title) = &loaded_thread.title {
            thread.name = Some(title.clone());
        }
        self.current_thread = Some(thread);
        self.transcript = loaded_thread
            .messages
            .into_iter()
            .map(|message| {
                let content = match message.content {
                    ThreadMessageContent::User { text, images } => {
                        TranscriptContent::User { text, images }
                    }
                    ThreadMessageContent::Assistant { text } => {
                        TranscriptContent::Assistant { text }
                    }
                    ThreadMessageContent::Activity(activity) => {
                        TranscriptContent::Activity(activity)
                    }
                };
                TranscriptEntry {
                    id: message.id,
                    content,
                }
            })
            .collect();
        self.active_run_transcript_start = self.transcript.len();
        self.session = SessionState::Disconnected;
        self.context_usage = loaded_thread.context_usage;
        self.running_activity_ids.clear();
        self.approvals.clear();
        self.elicitations.clear();
        self.pending_steers.clear();
        self.status = None;
    }

    pub fn has_active_turn(&self) -> bool {
        matches!(self.session, SessionState::InTurn(_))
    }

    /// Attaches an already-open session handle for a turn that is currently running.
    pub(crate) fn attach_active_turn(&mut self, handle: SessionHandle) {
        self.session = SessionState::InTurn(handle);
        self.status = Some(AgentStatus::Working);
    }

    pub(crate) fn is_running(&self) -> bool {
        self.has_active_turn() || !self.running_activity_ids.is_empty()
    }

    fn sync_background_status(&mut self) {
        if !self.running_activity_ids.is_empty() {
            self.status = Some(AgentStatus::RunningInBackground);
        } else if matches!(self.status, Some(AgentStatus::RunningInBackground)) {
            self.status = None;
        }
    }

    pub(super) fn session_closed(&mut self) {
        self.session = SessionState::Disconnected;
        self.running_activity_ids.clear();
        self.approvals.clear();
        self.elicitations.clear();
        self.status = None;
    }

    pub(crate) async fn close_session(&mut self) {
        if let Some(session) = self.session.disconnect() {
            session.close().await;
        }
        self.running_activity_ids.clear();
        self.approvals.clear();
        self.elicitations.clear();
        self.status = None;
    }

    pub(crate) fn matches_thread(&self, thread: &HarnessThread) -> bool {
        self.current_thread.as_ref().is_some_and(|current| {
            current.harness_id == thread.harness_id
                && current.working_dir == thread.working_dir
                && self.thread_id_aliases.contains(&thread.id)
        })
    }

    fn push_local_entry(
        &mut self,
        prefix: &str,
        content: TranscriptContent,
    ) -> TranscriptMessageId {
        let id = TranscriptMessageId::from(format!("{prefix}-{}", self.next_local_entry_id));
        self.next_local_entry_id += 1;
        self.transcript.push(TranscriptEntry {
            id: id.clone(),
            content,
        });
        id
    }

    fn push_entry(&mut self, entry: TranscriptEntry) {
        if matches!(entry.content, TranscriptContent::Activity(_))
            && let Some(existing) = self.transcript.iter_mut().rev().find(|existing| {
                existing.id == entry.id
                    && matches!(existing.content, TranscriptContent::Activity(_))
            })
        {
            *existing = entry;
            return;
        }
        let start = self.active_run_transcript_start.min(self.transcript.len());
        if let Some(existing) = self.transcript[start..]
            .iter_mut()
            .find(|existing| existing.id == entry.id)
        {
            *existing = entry;
        } else {
            self.transcript.push(entry);
        }
    }

    fn append_assistant_delta(&mut self, item_id: TranscriptMessageId, delta: String) {
        let start = self.active_run_transcript_start.min(self.transcript.len());
        if let Some(entry) = self.transcript[start..]
            .iter_mut()
            .find(|entry| entry.id == item_id)
        {
            match &mut entry.content {
                TranscriptContent::Assistant { text } => text.push_str(&delta),
                _ => {
                    entry.content = TranscriptContent::Assistant { text: delta };
                }
            }
        } else {
            self.transcript.push(TranscriptEntry {
                id: item_id,
                content: TranscriptContent::Assistant { text: delta },
            });
        }
    }

    pub(super) fn apply_run_event(&mut self, event: RunEvent) {
        match event {
            RunEvent::Status(status) => {
                self.status = Some(status);
            }
            RunEvent::ContextUsageUpdate(usage) => {
                self.context_usage = Some(usage);
            }
            RunEvent::ThreadIdChanged(id) => {
                self.thread_id_aliases.insert(id.clone());
                if let Some(thread) = &mut self.current_thread {
                    self.pending_listing |= thread.id != id;
                    thread.id = id;
                }
            }
            RunEvent::ThreadTitleChanged(title) => {
                if let Some(thread) = &mut self.current_thread {
                    thread.name = title;
                }
            }
            RunEvent::AssistantTextDelta { item_id, delta } => {
                self.append_assistant_delta(item_id, delta);
            }
            RunEvent::AssistantMessage { item_id, text } => {
                self.push_entry(TranscriptEntry {
                    id: item_id,
                    content: TranscriptContent::Assistant { text },
                });
            }
            RunEvent::UserMessage { text } => {
                self.push_local_entry(
                    "user-message",
                    TranscriptContent::User {
                        text,
                        images: Vec::new(),
                    },
                );
                self.active_run_transcript_start = self.transcript.len();
            }
            RunEvent::Activity { item_id, activity } => {
                if self.session.is_connected() && activity.status == Some(ActivityStatus::Running) {
                    self.running_activity_ids.insert(item_id.clone());
                } else {
                    self.running_activity_ids.remove(&item_id);
                }
                self.push_entry(TranscriptEntry {
                    id: item_id,
                    content: TranscriptContent::Activity(activity),
                });
                if !self.has_active_turn()
                    && self.approvals.is_empty()
                    && self.elicitations.is_empty()
                {
                    self.sync_background_status();
                }
            }
            RunEvent::ActivityRemoved { item_id } => {
                self.running_activity_ids.remove(&item_id);
                if let Some(index) = self.transcript.iter().rposition(|entry| {
                    entry.id == item_id && matches!(entry.content, TranscriptContent::Activity(_))
                }) {
                    self.transcript.remove(index);
                    if index < self.active_run_transcript_start {
                        self.active_run_transcript_start -= 1;
                    }
                }
                if !self.has_active_turn()
                    && self.approvals.is_empty()
                    && self.elicitations.is_empty()
                {
                    self.sync_background_status();
                }
            }
            RunEvent::SteerAccepted { id, text } => {
                if let Some(index) = self
                    .pending_steers
                    .iter()
                    .position(|pending| pending.id == id)
                {
                    let pending = self.pending_steers.remove(index);
                    self.push_entry(TranscriptEntry {
                        id: format!("accepted-{id}").into(),
                        content: TranscriptContent::User {
                            text,
                            images: pending.images,
                        },
                    });
                    self.active_run_transcript_start = self.transcript.len();
                }
            }
            RunEvent::SteerRejected { id, error } => {
                if let Some(pending) = self
                    .pending_steers
                    .iter_mut()
                    .find(|pending| pending.id == id)
                {
                    pending.error = Some(error.to_string());
                }
            }
            RunEvent::Diagnostic(message) => {
                self.push_local_entry("local-error", TranscriptContent::Error { text: message });
            }
            RunEvent::ApprovalRequired(request) => {
                self.status = Some(AgentStatus::WaitingForApproval);
                self.approvals.push_back(request);
            }
            RunEvent::ApprovalResolved { id } => {
                self.resolve_approval(&id);
            }
            RunEvent::ElicitationRequired(request) => {
                self.elicitations.push_back(request);
                self.sync_waiting_status();
            }
            RunEvent::ElicitationResolved { id } => {
                self.elicitations.retain(|request| request.id != id);
                self.sync_waiting_status();
            }
            RunEvent::Finished(outcome) => {
                for pending in &mut self.pending_steers {
                    if pending.error.is_none() {
                        pending.error = Some("Run ended before delivery was confirmed".to_owned());
                    }
                }
                self.session.finish_turn();
                self.status = None;
                if !matches!(outcome, RunOutcome::Succeeded) {
                    self.running_activity_ids.clear();
                }
                match outcome {
                    RunOutcome::Succeeded => {
                        self.sync_background_status();
                    }
                    RunOutcome::Failed(error) => {
                        self.push_local_entry(
                            "local-error",
                            TranscriptContent::Error {
                                text: error.to_string(),
                            },
                        );
                    }
                    RunOutcome::Cancelled => {
                        self.push_local_entry(
                            "local-system",
                            TranscriptContent::System {
                                text: "Cancelled".to_owned(),
                            },
                        );
                    }
                }
                self.active_run_transcript_start = self.transcript.len();
                self.approvals.clear();
                self.elicitations.clear();
            }
        }
    }

    pub(super) fn run_disconnected(&mut self) {
        for pending in &mut self.pending_steers {
            if pending.error.is_none() {
                pending.error = Some("Run ended before delivery was confirmed".to_owned());
            }
        }
        self.session_closed();
        self.active_run_transcript_start = self.transcript.len();
        self.status = None;
        self.push_local_entry(
            "local-error",
            TranscriptContent::Error {
                text: "Agent disconnected without reporting a result".to_owned(),
            },
        );
    }

    pub(super) async fn respond_to_approval(
        &mut self,
        id: String,
        decision: ApprovalDecision,
    ) -> anyhow::Result<()> {
        let Some(session) = self.session.handle() else {
            return Ok(());
        };
        if !self.approvals.iter().any(|approval| approval.id == id) {
            return Ok(());
        }
        session.respond(id.clone(), decision).await?;
        self.resolve_approval(&id);
        Ok(())
    }

    pub(super) fn has_blocking_elicitation(&self) -> bool {
        self.elicitations.iter().any(|request| request.blocks_turn)
    }

    fn resolve_approval(&mut self, id: &str) {
        let previous_count = self.approvals.len();
        self.approvals.retain(|approval| approval.id != id);
        if self.approvals.len() != previous_count {
            self.sync_waiting_status();
        }
    }

    fn sync_waiting_status(&mut self) {
        if !self.approvals.is_empty() {
            self.status = Some(AgentStatus::WaitingForApproval);
        } else if self.has_blocking_elicitation() {
            self.status = Some(AgentStatus::WaitingForInput);
        } else if self.has_active_turn() {
            self.status = Some(AgentStatus::Working);
        } else {
            self.status = None;
            self.sync_background_status();
        }
    }

    pub(super) async fn respond_to_elicitation(
        &mut self,
        id: String,
        action: ElicitationAction,
    ) -> anyhow::Result<()> {
        if let Some(session) = self.session.handle()
            && self.elicitations.iter().any(|request| request.id == id)
        {
            session.respond_elicitation(id.clone(), action).await?;
            self.elicitations.retain(|request| request.id != id);
            self.sync_waiting_status();
        }
        Ok(())
    }

    pub(super) async fn submit_prompt(
        &mut self,
        working_dir: PathBuf,
        prompt: String,
        images: Vec<PromptImage>,
        harness: &dyn Harness,
    ) -> anyhow::Result<PromptSubmission> {
        if self.current_thread.is_none() {
            return Ok(PromptSubmission::Ignored);
        }

        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() && images.is_empty() {
            return Ok(PromptSubmission::Ignored);
        }

        if !self.elicitations.is_empty() {
            anyhow::bail!("Resolve the pending question first");
        }
        if self.has_active_turn() {
            if !self.approvals.is_empty() {
                anyhow::bail!("Resolve the pending approval first");
            }

            let Some(session) = self.session.handle() else {
                return Ok(PromptSubmission::Ignored);
            };
            self.next_steer_id = self.next_steer_id.wrapping_add(1);
            let id = format!("local-steer-{}", self.next_steer_id);
            match session.steer(id.clone(), prompt.clone(), images.clone()) {
                Ok(()) => {
                    let entry_id = TranscriptMessageId::from(format!("accepted-{id}"));
                    self.pending_steers.push(PendingSteer {
                        id,
                        text: prompt,
                        images: images.clone(),
                        error: None,
                    });
                    return Ok(PromptSubmission::Steered { entry_id });
                }
                Err(error) => {
                    anyhow::bail!("Could not steer the running turn: {error}");
                }
            }
        }

        self.approvals.clear();
        self.elicitations.clear();
        self.status = Some(AgentStatus::Starting);
        if let Some(thread) = &mut self.current_thread
            && thread.preview.trim().is_empty()
        {
            thread.preview = prompt.lines().next().unwrap_or_default().to_owned();
        }
        let entry_id = self.push_local_entry(
            "local-user",
            TranscriptContent::User {
                text: prompt.clone(),
                images: images.clone(),
            },
        );
        self.active_run_transcript_start = self.transcript.len();
        let thread_id = self
            .current_thread
            .as_ref()
            .expect("checked above")
            .id
            .clone();

        let input = PromptInput {
            prompt,
            images,
            model_settings: self.model_settings.clone(),
            permission_mode: self.permission_mode,
        };

        if let Some(session) = self.session.handle() {
            if session.send_prompt(input.clone()).await.is_ok() {
                self.session.enter_turn();
                return Ok(PromptSubmission::Sent { entry_id });
            }
            self.session_closed();
            self.status = Some(AgentStatus::Starting);
        }

        let start_result = match harness.open_session(&working_dir, &thread_id).await {
            Ok(session) => match session.send_prompt(input).await {
                Ok(()) => Ok(session),
                Err(error) => {
                    session.close().await;
                    Err(error)
                }
            },
            Err(error) => Err(error),
        };

        match start_result {
            Ok(session) => {
                self.session = SessionState::InTurn(session);
                Ok(PromptSubmission::Sent { entry_id })
            }
            Err(error) => {
                self.status = None;
                self.push_local_entry(
                    "local-error",
                    TranscriptContent::Error {
                        text: error.to_string(),
                    },
                );
                Ok(PromptSubmission::SendFailed { entry_id })
            }
        }
    }
}
