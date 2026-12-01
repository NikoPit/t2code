use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
};

use super::App;
#[cfg(test)]
use t2code_harness::AgentActivityKind;
use t2code_harness::{
    AgentActivity, AgentStatus, ApprovalDecision, ApprovalRequest, Harness, HarnessThread,
    RunEvent, RunHandle, RunOutcome, RunRequest, ThreadMessage, ThreadMessageContent,
};

use futures_util::{StreamExt, future::pending, stream::FuturesUnordered};

pub type SessionId = u64;

pub struct RunUpdate {
    pub session_id: SessionId,
    pub event: Option<RunEvent>,
}

#[derive(Debug, Clone)]
pub struct TranscriptEntry {
    pub id: String,
    pub content: TranscriptContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFollowUp {
    pub id: String,
    pub text: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum TranscriptContent {
    User { text: String },
    Assistant { text: String },
    Activity(AgentActivity),
    System { text: String },
}

impl TranscriptEntry {
    #[cfg(test)]
    pub(crate) fn primary_text(&self) -> &str {
        match &self.content {
            TranscriptContent::User { text }
            | TranscriptContent::Assistant { text }
            | TranscriptContent::System { text } => text,
            TranscriptContent::Activity(activity) => match &activity.kind {
                AgentActivityKind::CommandExecution { command, .. } => command,
                AgentActivityKind::FileChange { change } => &change.path,
                AgentActivityKind::ToolCall { name, .. } => name,
                AgentActivityKind::McpCall { tool, .. } => tool,
            },
        }
    }
}

pub struct ThreadSession {
    thread_id_aliases: HashSet<String>,
    pub(super) pending_listing: bool,
    pub current_thread: Option<HarnessThread>,
    pub transcript: Vec<TranscriptEntry>,
    pub pending_follow_ups: Vec<PendingFollowUp>,
    pub active_run: Option<RunHandle>,
    pub status: Option<AgentStatus>,
    pub approvals: VecDeque<ApprovalRequest>,
    next_follow_up_id: u64,
}

impl ThreadSession {
    fn new() -> Self {
        Self {
            thread_id_aliases: HashSet::new(),
            pending_listing: false,
            current_thread: None,
            transcript: Vec::new(),
            pending_follow_ups: Vec::new(),
            active_run: None,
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
                    ThreadMessageContent::User { text } => TranscriptContent::User { text },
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
        self.approvals.clear();
        self.pending_follow_ups.clear();
        self.status = None;
    }

    pub(super) fn matches_thread(&self, thread: &HarnessThread) -> bool {
        self.current_thread.as_ref().is_some_and(|current| {
            current.working_dir == thread.working_dir && self.thread_id_aliases.contains(&thread.id)
        })
    }

    fn push_entry(&mut self, entry: TranscriptEntry) {
        if let Some(existing) = self
            .transcript
            .iter_mut()
            .find(|existing| existing.id == entry.id)
        {
            *existing = entry;
        } else {
            self.transcript.push(entry);
        }
    }

    fn append_assistant_delta(&mut self, item_id: String, delta: String) {
        if let Some(entry) = self.transcript.iter_mut().find(|entry| entry.id == item_id) {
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

    fn apply_run_event(&mut self, event: RunEvent) {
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
                if self
                    .pending_follow_ups
                    .iter()
                    .any(|pending| pending.id == id)
                {
                    self.pending_follow_ups.retain(|pending| pending.id != id);
                    self.push_entry(TranscriptEntry {
                        id: format!("accepted-{id}"),
                        content: TranscriptContent::User { text },
                    });
                }
            }
            RunEvent::FollowUpRejected { id, error } => {
                if let Some(pending) = self
                    .pending_follow_ups
                    .iter_mut()
                    .find(|pending| pending.id == id)
                {
                    pending.error = Some(error.to_string());
                    self.status = Some(AgentStatus::Error(format!(
                        "Could not send follow-up: {error}"
                    )));
                }
            }
            RunEvent::Diagnostic(message) => {
                self.status = Some(AgentStatus::Error(message));
            }
            RunEvent::ApprovalRequired(request) => {
                self.status = Some(AgentStatus::WaitingForApproval);
                self.push_entry(TranscriptEntry {
                    id: format!("approval-{}", request.id),
                    content: TranscriptContent::System {
                        text: format!("Approval requested:\n{}", request.description),
                    },
                });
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
                self.status = match outcome {
                    RunOutcome::Succeeded => None,
                    RunOutcome::Failed(error) => Some(AgentStatus::Error(error.to_string())),
                    RunOutcome::Cancelled => Some(AgentStatus::Cancelled),
                };
                self.active_run = None;
                self.approvals.clear();
            }
        }
    }

    fn run_disconnected(&mut self) {
        for pending in &mut self.pending_follow_ups {
            if pending.error.is_none() {
                pending.error = Some("Run ended before delivery was confirmed".to_owned());
            }
        }
        self.active_run = None;
        self.approvals.clear();
        self.status = Some(AgentStatus::Error(
            "Agent disconnected without reporting a result".to_owned(),
        ));
    }

    async fn respond_to_approval(&mut self, id: String, decision: ApprovalDecision) {
        let Some(run) = &self.active_run else {
            return;
        };
        if !self.approvals.iter().any(|approval| approval.id == id) {
            return;
        }
        match run.respond(id.clone(), decision).await {
            Ok(()) => {
                self.approvals.retain(|approval| approval.id != id);
                self.status = Some(if self.approvals.is_empty() {
                    AgentStatus::Working
                } else {
                    AgentStatus::WaitingForApproval
                });
            }
            Err(error) => self.status = Some(AgentStatus::Error(error.to_string())),
        }
    }

    async fn submit_prompt(
        &mut self,
        working_dir: PathBuf,
        prompt: String,
        harness: &impl Harness,
    ) -> bool {
        if self.current_thread.is_none() {
            return false;
        }

        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            return false;
        }

        if self.active_run.is_some() {
            if !self.approvals.is_empty() {
                self.status = Some(AgentStatus::Custom {
                    text: "Resolve the pending approval first".to_owned(),
                    show_spinner: false,
                });
                return false;
            }

            let Some(run) = self.active_run.as_ref() else {
                return false;
            };
            self.next_follow_up_id = self.next_follow_up_id.wrapping_add(1);
            let id = format!("local-follow-up-{}", self.next_follow_up_id);
            match run.queue_follow_up(id.clone(), prompt.clone()) {
                Ok(()) => {
                    self.pending_follow_ups.push(PendingFollowUp {
                        id,
                        text: prompt,
                        error: None,
                    });
                    return true;
                }
                Err(error) => {
                    self.status = Some(AgentStatus::Error(format!(
                        "Could not queue follow-up: {error}"
                    )));
                    return false;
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
        self.transcript.push(TranscriptEntry {
            id: format!("local-user-{}", self.transcript.len()),
            content: TranscriptContent::User {
                text: prompt.clone(),
            },
        });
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
            })
            .await
        {
            Ok(run) => self.active_run = Some(run),
            Err(error) => {
                self.status = Some(AgentStatus::Error(error.to_string()));
            }
        }
        true
    }
}

pub struct Conversation {
    unread_threads: super::unread_thread_store::UnreadThreadStore,
    sessions: HashMap<SessionId, ThreadSession>,
    focused: Option<SessionId>,
    next_session_id: SessionId,
}

impl Conversation {
    pub(crate) fn new() -> Self {
        Self {
            unread_threads: Default::default(),
            sessions: HashMap::new(),
            focused: None,
            next_session_id: 0,
        }
    }

    pub fn open(&mut self, thread: HarnessThread, messages: Vec<ThreadMessage>) {
        if self.focus_thread(&thread) {
            if self
                .focused_session()
                .is_some_and(|session| session.active_run.is_some())
            {
                return;
            }
            if let Some(session) = self.focused_session_mut() {
                session.open(thread, messages);
            }
            return;
        }

        self.next_session_id = self.next_session_id.wrapping_add(1);
        let id = self.next_session_id;
        let mut session = ThreadSession::new();
        session.open(thread, messages);
        self.sessions.insert(id, session);
        self.focused = Some(id);
    }

    pub fn focus_thread(&mut self, thread: &HarnessThread) -> bool {
        let candidate = self
            .sessions
            .iter()
            .find_map(|(id, session)| session.matches_thread(thread).then_some(*id));
        if let Some(id) = candidate {
            self.focused = Some(id);
            true
        } else {
            false
        }
    }

    pub fn is_thread_open(&self, thread: &HarnessThread) -> bool {
        self.sessions
            .values()
            .any(|session| session.matches_thread(thread))
    }

    pub fn thread_is_running(&self, thread: &HarnessThread) -> bool {
        self.sessions
            .values()
            .any(|session| session.active_run.is_some() && session.matches_thread(thread))
    }

    /// Whether an ended run has an unviewed result and should display `(Unread)`.
    /// An ended run may have succeeded, failed, been cancelled, or disconnected.
    pub fn thread_has_unread_completion(&self, thread: &HarnessThread) -> bool {
        !self.thread_is_running(thread) && self.unread_threads.contains(thread)
    }

    /// Clears the focused thread's `(Unread)` status and saves that it has been viewed.
    /// The UI calls this when opening the conversation or receiving updates while viewing it.
    pub fn mark_focused_completion_seen(&mut self) {
        if let Some(thread) = self
            .focused_session()
            .and_then(|session| session.current_thread.clone())
        {
            self.unread_threads.set(&thread, false);
        }
    }

    /// Restores which ended runs still have unviewed results after an app restart.
    pub fn load_unread_thread_store(&mut self, path: PathBuf) -> anyhow::Result<()> {
        self.unread_threads = super::unread_thread_store::UnreadThreadStore::load(path)?;
        Ok(())
    }

    pub fn take_unread_thread_store_error(&mut self) -> Option<anyhow::Error> {
        self.unread_threads.pending_save_error.take()
    }

    pub(super) fn sessions_mut(
        &mut self,
    ) -> impl Iterator<Item = (&SessionId, &mut ThreadSession)> {
        self.sessions.iter_mut()
    }

    pub fn focused_id(&self) -> Option<SessionId> {
        self.focused
    }

    pub fn focused_session(&self) -> Option<&ThreadSession> {
        self.focused.and_then(|id| self.session(id))
    }

    pub fn session(&self, id: SessionId) -> Option<&ThreadSession> {
        self.sessions.get(&id)
    }

    pub fn focused_session_mut(&mut self) -> Option<&mut ThreadSession> {
        self.focused.and_then(|id| self.sessions.get_mut(&id))
    }

    pub(super) fn session_mut(&mut self, id: SessionId) -> Option<&mut ThreadSession> {
        self.sessions.get_mut(&id)
    }

    pub(super) fn session_id_for_thread(&self, thread: &HarnessThread) -> Option<SessionId> {
        self.sessions
            .iter()
            .find_map(|(id, session)| session.matches_thread(thread).then_some(*id))
    }

    pub(super) fn remove_session(&mut self, session_id: SessionId) {
        self.sessions.remove(&session_id);
        if self.focused == Some(session_id) {
            self.focused = self.sessions.keys().next().copied();
        }
    }

    fn active_run_count(&self) -> usize {
        self.sessions
            .values()
            .filter(|session| session.active_run.is_some())
            .count()
    }
}

impl App {
    pub async fn next_run_event(&mut self) -> Option<RunUpdate> {
        let mut runs = FuturesUnordered::new();
        for (session_id, session) in &mut self.conversation.sessions {
            if let Some(run) = session.active_run.as_mut() {
                let session_id = *session_id;
                runs.push(async move { (session_id, run.next_event().await) });
            }
        }
        if runs.is_empty() {
            return pending().await;
        }
        let (session_id, event) = runs.next().await?;
        Some(RunUpdate { session_id, event })
    }

    pub fn apply_run_update(&mut self, event: Option<RunEvent>) {
        let Some(session_id) = self.conversation.focused_id() else {
            return;
        };
        self.apply_session_run_update(session_id, event);
    }

    pub fn apply_session_run_update(&mut self, session_id: SessionId, event: Option<RunEvent>) {
        let Some(session) = self.conversation.session_mut(session_id) else {
            return;
        };
        let thread_id_changed = matches!(event, Some(RunEvent::ThreadIdChanged(_)));
        let finished = matches!(event, Some(RunEvent::Finished(_)) | None);
        let previous_thread = session.current_thread.clone();
        match event {
            Some(event) => session.apply_run_event(event),
            None => session.run_disconnected(),
        }
        if thread_id_changed {
            self.threads.upsert_session_thread(session);
        }
        let current_thread = session.current_thread.clone();
        if let Some(thread) = current_thread {
            if thread_id_changed && let Some(previous) = previous_thread {
                let unread = self.conversation.unread_threads.contains(&previous);
                if unread {
                    self.conversation.unread_threads.set(&thread, true);
                    self.conversation.unread_threads.set(&previous, false);
                }
            }
            if finished {
                self.conversation.unread_threads.set(&thread, true);
            }
        }
    }

    pub async fn shutdown(&mut self) {
        for session in self.conversation.sessions.values() {
            if let Some(run) = &session.active_run {
                run.cancel();
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while self.conversation.active_run_count() > 0 {
                if let Some(update) = self.next_run_event().await {
                    self.apply_session_run_update(update.session_id, update.event);
                } else {
                    break;
                }
            }
        })
        .await;
    }

    pub fn apply_run_event(&mut self, event: RunEvent) {
        self.apply_run_update(Some(event));
    }

    /// Returns whether the prompt was accepted for dispatch.
    ///
    /// Follow-ups stay pending until the run reports that the backend accepted them.
    pub async fn submit_prompt(&mut self, prompt: String, harness: &impl Harness) -> bool {
        let Some(session) = self.conversation.focused_session() else {
            return false;
        };
        let working_dir = session
            .current_thread
            .as_ref()
            .and_then(|thread| thread.working_dir.clone())
            .unwrap_or_else(|| self.working_dir.clone());
        let session = self
            .conversation
            .focused_session_mut()
            .expect("focused session remains available");
        let accepted = session.submit_prompt(working_dir, prompt, harness).await;
        if accepted {
            self.threads.upsert_session_thread(session);
            self.conversation.mark_focused_completion_seen();
        }
        accepted
    }

    pub async fn respond_to_approval(&mut self, id: String, decision: ApprovalDecision) {
        if let Some(session) = self.conversation.focused_session_mut() {
            session.respond_to_approval(id, decision).await;
        }
    }

    pub fn cancel_run(&mut self) -> bool {
        let Some(session) = self.conversation.focused_session_mut() else {
            return false;
        };
        let Some(run) = &session.active_run else {
            return false;
        };
        run.cancel();
        session.status = Some(AgentStatus::Cancelling);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use t2code_harness::HarnessError;
    use t2code_harness::test_support::{TestHarness, test_thread};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn conversation_app() -> App {
        let mut app = App::new(std::env::temp_dir());
        app.conversation.open(test_thread(), Vec::new());
        app
    }

    #[test]
    fn unread_completion_survives_restarts_until_viewed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("unread.json");
        let thread = test_thread();
        let mut app = conversation_app();
        app.conversation
            .load_unread_thread_store(path.clone())
            .unwrap();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(app.conversation.take_unread_thread_store_error().is_none());
        drop(app);

        let mut reopened = App::new(std::env::temp_dir());
        reopened
            .conversation
            .load_unread_thread_store(path.clone())
            .unwrap();
        assert!(reopened.conversation.thread_has_unread_completion(&thread));
        let other_directory = HarnessThread {
            working_dir: Some(PathBuf::from("other")),
            ..thread.clone()
        };
        assert!(
            !reopened
                .conversation
                .thread_has_unread_completion(&other_directory)
        );
        reopened.conversation.open(thread.clone(), Vec::new());
        reopened.conversation.mark_focused_completion_seen();
        assert!(
            reopened
                .conversation
                .take_unread_thread_store_error()
                .is_none()
        );
        drop(reopened);

        let mut reopened_again = App::new(std::env::temp_dir());
        reopened_again
            .conversation
            .load_unread_thread_store(path)
            .unwrap();
        assert!(
            !reopened_again
                .conversation
                .thread_has_unread_completion(&thread)
        );
    }

    #[test]
    fn opening_thread_replaces_state_with_its_saved_messages() {
        let mut screen = Conversation::new();
        screen.open(
            HarnessThread {
                id: "thread-1".to_owned(),
                name: None,
                preview: String::new(),
                working_dir: None,
                model: "unknown".to_owned(),
                reasoning_effort: "default".to_owned(),
            },
            vec![ThreadMessage {
                id: "message-1".to_owned(),
                content: ThreadMessageContent::Assistant {
                    text: "Saved answer".to_owned(),
                },
            }],
        );

        assert_eq!(
            screen
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "thread-1"
        );
        assert_eq!(
            screen.focused_session().expect("thread is open").transcript[0].id,
            "message-1"
        );
        assert_eq!(
            screen.focused_session().expect("thread is open").transcript[0].primary_text(),
            "Saved answer"
        );
        assert!(matches!(
            &screen.focused_session().expect("thread is open").transcript[0].content,
            TranscriptContent::Assistant { .. }
        ));
    }

    #[tokio::test]
    async fn prompts_append_to_the_selected_persistent_thread() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        assert!(app.submit_prompt("first prompt".to_owned(), &harness).await);
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-0".to_owned(),
            text: "first answer".to_owned(),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(
            app.submit_prompt("second prompt".to_owned(), &harness)
                .await
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::Starting)
        );
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-1".to_owned(),
            text: "second answer".to_owned(),
        });
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .len(),
            4
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "first prompt"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[1]
                .primary_text(),
            "first answer"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[2]
                .primary_text(),
            "second prompt"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[3]
                .primary_text(),
            "second answer"
        );
        assert_eq!(
            &*harness.started_threads.lock().unwrap(),
            &["thread-1", "thread-1"]
        );
    }

    #[tokio::test]
    async fn prompts_use_the_selected_threads_working_directory() {
        let harness = TestHarness::default();
        let app_working_dir = std::path::PathBuf::from("workspace/startup");
        let thread_working_dir = std::path::PathBuf::from("workspace/thread");
        let mut app = App::new(app_working_dir);
        let mut thread = test_thread();
        thread.working_dir = Some(thread_working_dir.clone());
        app.conversation.open(thread, Vec::new());
        assert!(app.submit_prompt("hello".to_owned(), &harness).await);

        assert_eq!(
            &*harness.started_working_dirs.lock().unwrap(),
            &[thread_working_dir]
        );
    }

    #[tokio::test]
    async fn active_run_submissions_are_sent_as_follow_ups() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, mut requests) = mpsc::channel(1);
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));
        app.apply_run_event(RunEvent::Status(AgentStatus::Working));
        let backend = tokio::spawn(async move {
            let request = requests.recv().await.unwrap();
            assert_eq!(request.text, "check this result");
            request.id
        });

        assert!(
            app.submit_prompt("  check this result  ".to_owned(), &harness)
                .await
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups
                .len(),
            1
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups[0]
                .text,
            "check this result"
        );
        let id = backend.await.unwrap();
        app.apply_run_event(RunEvent::FollowUpAccepted {
            id,
            text: "check this result".to_owned(),
        });
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .len(),
            1
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "check this result"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::Working)
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups
                .is_empty()
        );
        assert!(AgentStatus::Working.show_spinner());
        assert!(harness.started_prompts.lock().unwrap().is_empty());
        drop(events);
    }

    #[tokio::test]
    async fn rejected_follow_up_stays_out_of_the_transcript_and_sets_error_status() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        let (_events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, mut requests) = mpsc::channel(1);
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));
        let backend = tokio::spawn(async move {
            let request = requests.recv().await.unwrap();
            request.id
        });

        assert!(
            app.submit_prompt("please continue".to_owned(), &harness)
                .await
        );
        let id = backend.await.unwrap();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups
                .len(),
            1
        );
        app.apply_run_event(RunEvent::FollowUpRejected {
            id,
            error: HarnessError::Other("turn already completed".to_owned()),
        });
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups[0]
                .text,
            "please continue"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups[0]
                .error
                .as_deref(),
            Some("turn already completed")
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status,
            Some(AgentStatus::Error(
                "Could not send follow-up: turn already completed".to_owned()
            ))
        );
    }

    #[tokio::test]
    async fn disconnected_run_clears_pending_state_and_stops_polling() {
        let mut app = conversation_app();
        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));
        app.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "cargo test".to_owned(),
        })));
        app.apply_run_update(Some(RunEvent::Status(AgentStatus::Working)));
        drop(events);

        let update = app.next_run_event().await.unwrap();
        assert!(update.event.is_none());
        app.apply_session_run_update(update.session_id, update.event);
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .active_run
                .is_none()
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .is_empty()
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status,
            Some(AgentStatus::Error(
                "Agent disconnected without reporting a result".to_owned()
            ))
        );
        assert!(futures_util::FutureExt::now_or_never(app.next_run_event()).is_none());
    }

    #[tokio::test]
    async fn concurrent_sessions_keep_their_runs_and_route_background_events() {
        let thread_a = test_thread();
        let thread_b = HarnessThread {
            id: "thread-2".to_owned(),
            name: Some("Second thread".to_owned()),
            preview: String::new(),
            working_dir: thread_a.working_dir.clone(),
            model: "unknown".to_owned(),
            reasoning_effort: "default".to_owned(),
        };
        let mut app = App::new(std::env::temp_dir());
        app.conversation.open(thread_a.clone(), Vec::new());
        let session_a = app.conversation.focused_id().unwrap();
        let (events_a, receiver_a) = mpsc::channel(4);
        let (approvals_a, _) = mpsc::channel(1);
        let (follow_ups_a, _) = mpsc::channel(1);
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver_a,
            CancellationToken::new(),
            approvals_a,
            follow_ups_a,
        ));

        app.conversation.open(thread_b.clone(), Vec::new());
        let session_b = app.conversation.focused_id().unwrap();
        let (events_b, receiver_b) = mpsc::channel(4);
        let (approvals_b, _) = mpsc::channel(1);
        let (follow_ups_b, _) = mpsc::channel(1);
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver_b,
            CancellationToken::new(),
            approvals_b,
            follow_ups_b,
        ));
        assert_ne!(session_a, session_b);

        events_a
            .send(RunEvent::AssistantMessage {
                item_id: "message-a".to_owned(),
                text: "background answer".to_owned(),
            })
            .await
            .unwrap();
        let update_a = app.next_run_event().await.unwrap();
        assert_eq!(update_a.session_id, session_a);
        app.apply_session_run_update(update_a.session_id, update_a.event);

        assert!(app.conversation.focus_thread(&thread_a));
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .active_run
                .is_some()
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "background answer"
        );
        assert!(app.conversation.focus_thread(&thread_b));
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .active_run
                .is_some()
        );

        events_b
            .send(RunEvent::AssistantMessage {
                item_id: "message-b".to_owned(),
                text: "second answer".to_owned(),
            })
            .await
            .unwrap();
        let update_b = app.next_run_event().await.unwrap();
        assert_eq!(update_b.session_id, session_b);
        app.apply_session_run_update(update_b.session_id, update_b.event);
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "second answer"
        );
    }

    #[test]
    fn failed_run_sets_an_error_status() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Failed(HarnessError::Other(
            "Codex could not resume the thread".to_owned(),
        ))));

        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status,
            Some(AgentStatus::Error(
                "Codex could not resume the thread".to_owned()
            ))
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
    }

    #[test]
    fn busy_thread_failure_shows_a_readable_status() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Failed(
            HarnessError::ThreadBusy,
        )));

        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status,
            Some(AgentStatus::Error(
                "This conversation already has a run in progress.".to_owned()
            ))
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .active_run
                .is_none()
        );
    }

    #[test]
    fn rejected_follow_up_formats_a_known_error_in_pending_state_and_status() {
        let mut app = conversation_app();
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .pending_follow_ups
            .push(PendingFollowUp {
                id: "follow-up-1".to_owned(),
                text: "please continue".to_owned(),
                error: None,
            });
        app.apply_run_event(RunEvent::FollowUpRejected {
            id: "follow-up-1".to_owned(),
            error: HarnessError::Timeout,
        });

        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups[0]
                .error
                .as_deref(),
            Some("The agent did not respond in time.")
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status,
            Some(AgentStatus::Error(
                "Could not send follow-up: The agent did not respond in time.".to_owned()
            ))
        );
    }

    #[test]
    fn assistant_deltas_append_and_final_message_replaces_the_streamed_text() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "item-1".to_owned(),
            delta: "partial".to_owned(),
        });
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "item-1".to_owned(),
            delta: " response".to_owned(),
        });
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "partial response"
        );

        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-1".to_owned(),
            text: "complete response".to_owned(),
        });
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .len(),
            1
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "complete response"
        );
    }

    #[test]
    fn run_can_replace_a_turnless_codex_thread_id() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::ThreadIdChanged("persisted-thread".to_owned()));

        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .current_thread
                .as_ref()
                .unwrap()
                .id,
            "persisted-thread"
        );
    }

    #[tokio::test]
    async fn prompt_submission_rejects_missing_threads_empty_text_and_overlapping_runs() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir());
        assert!(!app.submit_prompt("hello".to_owned(), &harness).await);
        assert!(app.conversation.focused_session().is_none());

        app.conversation.open(test_thread(), Vec::new());
        assert!(!app.submit_prompt(" \n ".to_owned(), &harness).await);
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
        assert!(harness.started_prompts.lock().unwrap().is_empty());

        assert!(
            app.submit_prompt("  hello\nworld  ".to_owned(), &harness)
                .await
        );
        assert!(!app.submit_prompt("second".to_owned(), &harness).await);
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .len(),
            1
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "hello\nworld"
        );
        assert_eq!(&*harness.started_prompts.lock().unwrap(), &["hello\nworld"]);
    }

    #[tokio::test]
    async fn approvals_and_cancellation_work_without_terminal_input() {
        use t2code_harness::ApprovalDecision;

        let mut app = conversation_app();
        let (_events, receiver) = mpsc::channel(1);
        let (approvals, mut responses) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            cancel.clone(),
            approvals,
            follow_ups,
        ));
        app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "cargo test".to_owned(),
        }));
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::WaitingForApproval)
        );
        assert!(!AgentStatus::WaitingForApproval.show_spinner());

        app.respond_to_approval("unknown".to_owned(), ApprovalDecision::Allow)
            .await;
        assert!(responses.try_recv().is_err());
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .len(),
            1
        );

        app.respond_to_approval("approval-1".to_owned(), ApprovalDecision::Deny)
            .await;
        let response = responses.try_recv().unwrap();
        assert_eq!(response.id, "approval-1");
        assert!(matches!(response.decision, ApprovalDecision::Deny));
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .is_empty()
        );

        assert!(app.cancel_run());
        assert!(cancel.is_cancelled());
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::Cancelling)
        );
        assert!(AgentStatus::Cancelling.show_spinner());
        app.apply_run_event(RunEvent::Finished(RunOutcome::Cancelled));
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::Cancelled)
        );
        assert!(!app.cancel_run());
    }
}
