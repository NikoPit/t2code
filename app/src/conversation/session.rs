use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

use t2code_harness::{
    AgentStatus, ApprovalDecision, ApprovalRequest, Harness, HarnessThread, ModelSettings,
    PromptImage, RunEvent, RunHandle, RunOutcome, RunRequest, ThreadMessage, ThreadMessageContent,
};

use super::{
    PendingFollowUp, PromptSubmission, TranscriptContent, TranscriptEntry, TranscriptMessageId,
};

pub struct ThreadSession {
    thread_id_aliases: HashSet<String>,
    pub(crate) pending_listing: bool,
    pub(crate) model_settings: ModelSettings,
    pub current_thread: Option<HarnessThread>,
    pub transcript: Vec<TranscriptEntry>,
    pub pending_follow_ups: Vec<PendingFollowUp>,
    pub active_run: Option<RunHandle>,
    active_run_transcript_start: usize,
    pub status: Option<AgentStatus>,
    pub approvals: VecDeque<ApprovalRequest>,
    next_follow_up_id: u64,
}

impl ThreadSession {
    pub(super) fn new() -> Self {
        Self {
            thread_id_aliases: HashSet::new(),
            pending_listing: false,
            model_settings: ModelSettings::default(),
            current_thread: None,
            transcript: Vec::new(),
            pending_follow_ups: Vec::new(),
            active_run: None,
            active_run_transcript_start: 0,
            status: None,
            approvals: VecDeque::new(),
            next_follow_up_id: 0,
        }
    }

    pub fn open(&mut self, thread: HarnessThread, messages: Vec<ThreadMessage>) {
        self.thread_id_aliases.insert(thread.id.clone());
        self.current_thread = Some(thread);
        self.transcript = messages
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
        self.approvals.clear();
        self.pending_follow_ups.clear();
        self.status = None;
    }

    pub(crate) fn matches_thread(&self, thread: &HarnessThread) -> bool {
        self.current_thread.as_ref().is_some_and(|current| {
            current.harness_id == thread.harness_id
                && current.working_dir == thread.working_dir
                && self.thread_id_aliases.contains(&thread.id)
        })
    }

    fn push_local_entry(&mut self, prefix: &str, content: TranscriptContent) {
        let id = format!("{prefix}-{}", self.transcript.len()).into();
        self.transcript.push(TranscriptEntry { id, content });
    }

    fn push_entry(&mut self, entry: TranscriptEntry) {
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
            RunEvent::ThreadIdChanged(id) => {
                self.thread_id_aliases.insert(id.clone());
                if let Some(thread) = &mut self.current_thread {
                    self.pending_listing |= thread.id != id;
                    thread.id = id;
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
            RunEvent::Activity { item_id, activity } => {
                self.push_entry(TranscriptEntry {
                    id: item_id,
                    content: TranscriptContent::Activity(activity),
                });
            }
            RunEvent::FollowUpAccepted { id, text } => {
                if let Some(index) = self
                    .pending_follow_ups
                    .iter()
                    .position(|pending| pending.id == id)
                {
                    let pending = self.pending_follow_ups.remove(index);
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
            RunEvent::FollowUpRejected { id, error } => {
                if let Some(pending) = self
                    .pending_follow_ups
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
                self.approvals.retain(|request| request.id != id);
                if self.approvals.is_empty() && self.active_run.is_some() {
                    self.status = Some(AgentStatus::Working);
                }
            }
            RunEvent::Finished(outcome) => {
                for pending in &mut self.pending_follow_ups {
                    if pending.error.is_none() {
                        pending.error = Some("Run ended before delivery was confirmed".to_owned());
                    }
                }
                match outcome {
                    RunOutcome::Succeeded => {}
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
                self.status = None;
                self.active_run = None;
                self.active_run_transcript_start = self.transcript.len();
                self.approvals.clear();
            }
        }
    }

    pub(super) fn run_disconnected(&mut self) {
        for pending in &mut self.pending_follow_ups {
            if pending.error.is_none() {
                pending.error = Some("Run ended before delivery was confirmed".to_owned());
            }
        }
        self.active_run = None;
        self.active_run_transcript_start = self.transcript.len();
        self.approvals.clear();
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
        let Some(run) = &self.active_run else {
            return Ok(());
        };
        if !self.approvals.iter().any(|approval| approval.id == id) {
            return Ok(());
        }
        run.respond(id.clone(), decision).await?;
        self.approvals.retain(|approval| approval.id != id);
        self.status = Some(if self.approvals.is_empty() {
            AgentStatus::Working
        } else {
            AgentStatus::WaitingForApproval
        });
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

        if self.active_run.is_some() {
            if !self.approvals.is_empty() {
                anyhow::bail!("Resolve the pending approval first");
            }

            let Some(run) = self.active_run.as_ref() else {
                return Ok(PromptSubmission::Ignored);
            };
            self.next_follow_up_id = self.next_follow_up_id.wrapping_add(1);
            let id = format!("local-follow-up-{}", self.next_follow_up_id);
            match run.queue_follow_up(id.clone(), prompt.clone(), images.clone()) {
                Ok(()) => {
                    let entry_id = TranscriptMessageId::from(format!("accepted-{id}"));
                    self.pending_follow_ups.push(PendingFollowUp {
                        id,
                        text: prompt,
                        images: images.clone(),
                        error: None,
                    });
                    return Ok(PromptSubmission::QueuedFollowUp { entry_id });
                }
                Err(error) => {
                    anyhow::bail!("Could not queue follow-up: {error}");
                }
            }
        }

        self.approvals.clear();
        self.status = Some(AgentStatus::Starting);
        if let Some(thread) = &mut self.current_thread
            && thread.preview.trim().is_empty()
        {
            thread.preview = prompt.lines().next().unwrap_or_default().to_owned();
        }
        let entry_id = TranscriptMessageId::from(format!("local-user-{}", self.transcript.len()));
        self.transcript.push(TranscriptEntry {
            id: entry_id.clone(),
            content: TranscriptContent::User {
                text: prompt.clone(),
                images: images.clone(),
            },
        });
        self.active_run_transcript_start = self.transcript.len();
        let thread_id = self
            .current_thread
            .as_ref()
            .expect("checked above")
            .id
            .clone();

        match harness
            .start(RunRequest {
                working_dir,
                thread_id,
                prompt,
                images,
                model_settings: self.model_settings.clone(),
            })
            .await
        {
            Ok(run) => {
                self.active_run = Some(run);
                Ok(PromptSubmission::Started { entry_id })
            }
            Err(error) => {
                self.status = None;
                self.push_local_entry(
                    "local-error",
                    TranscriptContent::Error {
                        text: error.to_string(),
                    },
                );
                Ok(PromptSubmission::StartFailed { entry_id })
            }
        }
    }
}
