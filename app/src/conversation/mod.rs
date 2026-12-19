use std::{collections::HashMap, path::PathBuf};

#[cfg(test)]
use t2code_harness::AgentActivityKind;
pub use t2code_harness::TranscriptMessageId;
use t2code_harness::{
    AgentActivity, HarnessId, HarnessThread, LoadedThread, PermissionMode, RunEvent,
};

mod run;
mod session;

pub use session::{SessionState, ThreadSession};

pub type SessionId = u64;

pub struct RunUpdate {
    pub session_id: SessionId,
    pub event: Option<RunEvent>,
}

/// Outcome of sending a prompt to the focused conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptSubmission {
    /// No thread was open, or the prompt had neither text nor images.
    Ignored,
    /// Sent the prompt to the agent (starting a turn on the current thread) under `entry_id`.
    Sent { entry_id: TranscriptMessageId },
    /// Recorded the user message under `entry_id`, but sending it to the agent failed and appended
    /// an error to the transcript.
    SendFailed { entry_id: TranscriptMessageId },
    /// Injected a steer into the in-progress turn; once accepted it appears under `entry_id`.
    Steered { entry_id: TranscriptMessageId },
}

impl PromptSubmission {
    /// Returns the transcript entry ID for submissions that were recorded or queued.
    pub fn entry_id(&self) -> Option<&TranscriptMessageId> {
        match self {
            Self::Ignored => None,
            Self::Sent { entry_id }
            | Self::SendFailed { entry_id }
            | Self::Steered { entry_id } => Some(entry_id),
        }
    }

    pub fn into_entry_id(self) -> Option<TranscriptMessageId> {
        match self {
            Self::Ignored => None,
            Self::Sent { entry_id }
            | Self::SendFailed { entry_id }
            | Self::Steered { entry_id } => Some(entry_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptEntry {
    pub id: TranscriptMessageId,
    pub content: TranscriptContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSteer {
    pub id: String,
    pub text: String,
    pub images: Vec<t2code_harness::PromptImage>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptContent {
    User {
        text: String,
        images: Vec<t2code_harness::PromptImage>,
    },
    Assistant {
        text: String,
    },
    Activity(AgentActivity),
    System {
        text: String,
    },
    Error {
        text: String,
    },
}

impl TranscriptEntry {
    #[cfg(test)]
    pub(crate) fn primary_text(&self) -> &str {
        match &self.content {
            TranscriptContent::User { text, .. }
            | TranscriptContent::Assistant { text }
            | TranscriptContent::System { text }
            | TranscriptContent::Error { text } => text,
            TranscriptContent::Activity(activity) => match &activity.kind {
                AgentActivityKind::CommandExecution { command, .. } => command,
                AgentActivityKind::FileChange { changes } => {
                    changes.first().map_or("", |change| change.path.as_str())
                }
                AgentActivityKind::Search { name, .. }
                | AgentActivityKind::Read { name, .. }
                | AgentActivityKind::Fetch { name, .. }
                | AgentActivityKind::ToolCall { name, .. } => name,
                AgentActivityKind::McpCall { tool, .. } => tool,
                AgentActivityKind::Thinking { text } => text,
                AgentActivityKind::ContextCompaction { .. } => "Compacted",
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    WaitingForApproval,
    WaitingForInput,
    Unread,
    Running,
    Idle,
}

pub struct Conversation {
    pub(super) unread_threads: super::unread_thread_store::UnreadThreadStore,
    pub(super) sessions: HashMap<SessionId, ThreadSession>,
    focused: Option<SessionId>,
    next_session_id: SessionId,
    default_permission_mode: PermissionMode,
}

impl Conversation {
    pub(crate) fn new(default_permission_mode: PermissionMode) -> Self {
        Self {
            unread_threads: Default::default(),
            sessions: HashMap::new(),
            focused: None,
            next_session_id: 0,
            default_permission_mode,
        }
    }

    pub fn open(&mut self, thread: HarnessThread, loaded_thread: LoadedThread) {
        if self.focus_thread(&thread) {
            if self
                .focused_session()
                .is_some_and(|session| session.session.is_connected() || session.is_running())
            {
                return;
            }
            if let Some(session) = self.focused_session_mut() {
                session.open(thread, loaded_thread);
            }
            return;
        }

        self.next_session_id = self.next_session_id.wrapping_add(1);
        let id = self.next_session_id;
        let mut session = ThreadSession::new(self.default_permission_mode);
        session.open(thread, loaded_thread);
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
            .any(|session| session.is_running() && session.matches_thread(thread))
    }

    pub fn thread_is_waiting_for_approval(&self, thread: &HarnessThread) -> bool {
        self.sessions.values().any(|session| {
            session.session.is_connected()
                && !session.approvals.is_empty()
                && session.matches_thread(thread)
        })
    }

    pub fn thread_is_waiting_for_input(&self, thread: &HarnessThread) -> bool {
        self.sessions.values().any(|session| {
            session.session.is_connected()
                && session.has_blocking_elicitation()
                && session.matches_thread(thread)
        })
    }

    /// Whether an ended run has an unviewed result and should display `(Unread)`.
    /// An ended run may have succeeded, failed, been cancelled, or disconnected.
    pub fn thread_has_unread_completion(&self, thread: &HarnessThread) -> bool {
        !self.thread_is_running(thread) && self.unread_threads.contains(thread)
    }

    pub fn thread_state(&self, thread: &HarnessThread) -> ThreadState {
        if self.thread_is_waiting_for_approval(thread) {
            ThreadState::WaitingForApproval
        } else if self.thread_is_waiting_for_input(thread) {
            ThreadState::WaitingForInput
        } else if self.thread_has_unread_completion(thread) {
            ThreadState::Unread
        } else if self.thread_is_running(thread) {
            ThreadState::Running
        } else {
            ThreadState::Idle
        }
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

    /// Restores which ended runs for `harness_id` still have unviewed results after an app restart.
    pub fn load_unread_thread_store(
        &mut self,
        harness_id: HarnessId,
        path: PathBuf,
    ) -> anyhow::Result<()> {
        self.unread_threads.load(harness_id, path)
    }

    pub fn take_unread_thread_store_error(&mut self) -> Option<anyhow::Error> {
        self.unread_threads.take_pending_save_error()
    }

    pub(crate) fn take_failed_steer(&mut self) -> Option<PendingSteer> {
        let session = self.focused_session_mut()?;
        let index = session
            .pending_steers
            .iter()
            .rposition(|pending| pending.error.is_some())?;
        Some(session.pending_steers.remove(index))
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

    pub(super) fn active_run_count(&self) -> usize {
        self.sessions
            .values()
            .filter(|session| session.has_active_turn())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use t2code_harness::test_support::{TestHarness, test_thread};
    use t2code_harness::{
        ActivityStatus, AgentStatus, ApprovalRequest, HarnessError, PromptImage, RunOutcome,
        SessionCommand, SessionHandle, ThreadMessage, ThreadMessageContent,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn conversation_app() -> App {
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.conversation
            .open(test_thread(), LoadedThread::default());
        app
    }

    #[tokio::test]
    async fn resolving_background_approval_clears_waiting_status() {
        let mut app = conversation_app();
        let harness = TestHarness::default();
        app.submit_prompt("Start".to_owned(), Vec::new(), &harness)
            .await
            .unwrap();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "background".to_owned(),
            description: "Approve background work".to_owned(),
            can_allow_for_session: false,
        }));
        app.apply_run_event(RunEvent::ApprovalResolved {
            id: "background".to_owned(),
        });
        let session = app.conversation().focused_session().unwrap();
        assert!(session.approvals.is_empty());
        assert_eq!(session.status, None);
    }

    #[test]
    fn unread_completion_survives_restarts_until_viewed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("unread.json");
        let thread = test_thread();
        let mut app = conversation_app();
        app.conversation
            .load_unread_thread_store(HarnessId::from("test"), path.clone())
            .unwrap();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(app.conversation.take_unread_thread_store_error().is_none());
        drop(app);

        let mut reopened = App::new(std::env::temp_dir(), crate::Config::default());
        reopened
            .conversation
            .load_unread_thread_store(HarnessId::from("test"), path.clone())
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
        reopened
            .conversation
            .open(thread.clone(), LoadedThread::default());
        reopened.conversation.mark_focused_completion_seen();
        assert!(
            reopened
                .conversation
                .take_unread_thread_store_error()
                .is_none()
        );
        drop(reopened);

        let mut reopened_again = App::new(std::env::temp_dir(), crate::Config::default());
        reopened_again
            .conversation
            .load_unread_thread_store(HarnessId::from("test"), path)
            .unwrap();
        assert!(
            !reopened_again
                .conversation
                .thread_has_unread_completion(&thread)
        );
    }

    #[test]
    fn opening_thread_replaces_state_with_its_saved_messages() {
        let mut screen = Conversation::new(PermissionMode::Auto);
        screen.open(
            HarnessThread {
                id: "thread-1".to_owned(),
                harness_id: HarnessId::from("test"),
                updated_at: None,
                name: None,
                preview: String::new(),
                working_dir: None,
                model: None,
                reasoning_effort: None,
            },
            LoadedThread {
                messages: vec![ThreadMessage {
                    id: "message-1".into(),
                    content: ThreadMessageContent::Assistant {
                        text: "Saved answer".to_owned(),
                    },
                }],
                ..Default::default()
            },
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
            screen.focused_session().expect("thread is open").transcript[0]
                .id
                .as_str(),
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
        assert!(matches!(
            app.submit_prompt("first prompt".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Sent { .. }
        ));
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-0".into(),
            text: "first answer".to_owned(),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(matches!(
            app.submit_prompt("second prompt".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Sent { .. }
        ));
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::Starting)
        );
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-1".into(),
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
        let mut app = App::new(app_working_dir, crate::Config::default());
        let mut thread = test_thread();
        thread.working_dir = Some(thread_working_dir.clone());
        app.conversation.open(thread, LoadedThread::default());
        assert!(matches!(
            app.submit_prompt("hello".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Sent { .. }
        ));

        assert_eq!(
            &*harness.started_working_dirs.lock().unwrap(),
            &[thread_working_dir]
        );
    }

    #[tokio::test]
    async fn active_run_submissions_steer_the_running_turn() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        let (events, receiver) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(
                SessionHandle::new(receiver, cmd_tx, CancellationToken::new()).with_steering(true),
            );
        }
        app.apply_run_event(RunEvent::Status(AgentStatus::Working));
        let image = PromptImage {
            mime_type: "image/png".to_owned(),
            data: b"image".to_vec().into(),
        };
        let backend = tokio::spawn(async move {
            let Some(SessionCommand::Steer(request)) = commands.recv().await else {
                panic!("expected Steer command");
            };
            assert_eq!(request.text, "check this result");
            assert_eq!(request.images.len(), 1);
            request.id
        });

        assert!(matches!(
            app.submit_prompt("  check this result  ".to_owned(), vec![image], &harness)
                .await
                .unwrap(),
            PromptSubmission::Steered { .. }
        ));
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
                .pending_steers
                .len(),
            1
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_steers[0]
                .text,
            "check this result"
        );
        let id = backend.await.unwrap();
        app.apply_run_event(RunEvent::SteerAccepted {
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
        let transcript = &app
            .conversation
            .focused_session()
            .expect("thread is open")
            .transcript[0];
        let TranscriptContent::User { images, .. } = &transcript.content else {
            panic!("an accepted steer should be a user message");
        };
        assert_eq!(images.len(), 1);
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
                .pending_steers
                .is_empty()
        );
        assert!(AgentStatus::Working.show_spinner());
        assert!(harness.started_prompts.lock().unwrap().is_empty());
        drop(events);
    }

    #[tokio::test]
    async fn rejected_steer_stays_out_of_the_transcript_and_sets_error_status() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        let (_events, receiver) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(
                SessionHandle::new(receiver, cmd_tx, CancellationToken::new()).with_steering(true),
            );
        }
        let backend = tokio::spawn(async move {
            let Some(SessionCommand::Steer(request)) = commands.recv().await else {
                panic!("expected Steer command");
            };
            request.id
        });

        assert!(matches!(
            app.submit_prompt("please continue".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Steered { .. }
        ));
        let id = backend.await.unwrap();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_steers
                .len(),
            1
        );
        app.apply_run_event(RunEvent::SteerRejected {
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
                .pending_steers[0]
                .text,
            "please continue"
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .pending_steers[0]
                .error
                .as_deref(),
            Some("turn already completed")
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .is_none()
        );
    }

    #[tokio::test]
    async fn disconnected_run_clears_pending_state_and_stops_polling() {
        let mut app = conversation_app();
        let (events, receiver) = mpsc::channel(1);
        let (cmd_tx, _commands) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }
        app.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "cargo test".to_owned(),
            can_allow_for_session: false,
        })));
        app.apply_run_update(Some(RunEvent::Status(AgentStatus::Working)));
        drop(events);

        let update = app.next_run_event().await.unwrap();
        assert!(update.event.is_none());
        app.apply_session_run_update(update.session_id, update.event);
        assert!(
            !app.conversation
                .focused_session()
                .expect("thread is open")
                .has_active_turn()
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .is_empty()
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .is_none()
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .last()
                .map(|entry| &entry.content),
            Some(&TranscriptContent::Error {
                text: "Agent disconnected without reporting a result".to_owned(),
            })
        );
        assert!(futures_util::FutureExt::now_or_never(app.next_run_event()).is_none());
    }

    #[tokio::test]
    async fn concurrent_sessions_keep_their_runs_and_route_background_events() {
        let thread_a = test_thread();
        let thread_b = HarnessThread {
            id: "thread-2".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("Second thread".to_owned()),
            preview: String::new(),
            working_dir: thread_a.working_dir.clone(),
            model: None,
            reasoning_effort: None,
        };
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.conversation
            .open(thread_a.clone(), LoadedThread::default());
        let session_a = app.conversation.focused_id().unwrap();
        let (events_a, receiver_a) = mpsc::channel(4);
        let (cmd_a, _cmd_rx_a) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(SessionHandle::new(
                receiver_a,
                cmd_a,
                CancellationToken::new(),
            ));
        }

        app.conversation
            .open(thread_b.clone(), LoadedThread::default());
        let session_b = app.conversation.focused_id().unwrap();
        let (events_b, receiver_b) = mpsc::channel(4);
        let (cmd_b, _cmd_rx_b) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(SessionHandle::new(
                receiver_b,
                cmd_b,
                CancellationToken::new(),
            ));
        }
        assert_ne!(session_a, session_b);

        events_a
            .send(RunEvent::AssistantMessage {
                item_id: "message-a".into(),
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
                .has_active_turn()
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
                .has_active_turn()
        );

        events_b
            .send(RunEvent::AssistantMessage {
                item_id: "message-b".into(),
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

    #[tokio::test]
    async fn concurrent_ready_session_events_are_not_dropped() {
        let thread_a = test_thread();
        let thread_b = HarnessThread {
            id: "thread-2".to_owned(),
            harness_id: HarnessId::from("test"),
            updated_at: None,
            name: Some("Second thread".to_owned()),
            preview: String::new(),
            working_dir: thread_a.working_dir.clone(),
            model: None,
            reasoning_effort: None,
        };
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.conversation
            .open(thread_a, t2code_harness::LoadedThread::default());
        let (events_a, receiver_a) = mpsc::channel(2);
        let (commands_a, _) = mpsc::unbounded_channel();
        app.conversation.focused_session_mut().unwrap().session = SessionState::InTurn(
            SessionHandle::new(receiver_a, commands_a, CancellationToken::new()),
        );
        app.conversation
            .open(thread_b, t2code_harness::LoadedThread::default());
        let (events_b, receiver_b) = mpsc::channel(2);
        let (commands_b, _) = mpsc::unbounded_channel();
        app.conversation.focused_session_mut().unwrap().session = SessionState::InTurn(
            SessionHandle::new(receiver_b, commands_b, CancellationToken::new()),
        );

        events_a
            .send(RunEvent::Status(AgentStatus::Working))
            .await
            .unwrap();
        events_b
            .send(RunEvent::Finished(RunOutcome::Succeeded))
            .await
            .unwrap();

        let first = app.next_run_event().await.unwrap();
        let second = app.next_run_event().await.unwrap();
        let events = [first.event, second.event];
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Some(RunEvent::Status(AgentStatus::Working))))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Some(RunEvent::Finished(RunOutcome::Succeeded))))
        );
    }

    #[test]
    fn failed_run_appends_error_to_transcript() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Failed(HarnessError::Other(
            "Codex could not resume the thread".to_owned(),
        ))));

        let session = app.conversation.focused_session().expect("thread is open");
        assert!(session.status.is_none());
        assert_eq!(
            session.transcript.last().map(|entry| &entry.content),
            Some(&TranscriptContent::Error {
                text: "Codex could not resume the thread".to_owned(),
            })
        );
    }

    #[test]
    fn busy_thread_failure_appends_readable_error_to_transcript() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Failed(
            HarnessError::ThreadBusy,
        )));

        let session = app.conversation.focused_session().expect("thread is open");
        assert!(session.status.is_none());
        assert!(!session.has_active_turn());
        assert_eq!(
            session.transcript.last().map(|entry| &entry.content),
            Some(&TranscriptContent::Error {
                text: "This conversation already has a run in progress.".to_owned(),
            })
        );
    }

    #[test]
    fn rejected_steer_formats_a_known_error_in_pending_state() {
        let mut app = conversation_app();
        app.conversation
            .focused_session_mut()
            .expect("thread is open")
            .pending_steers
            .push(PendingSteer {
                id: "steer-1".to_owned(),
                text: "please continue".to_owned(),
                images: Vec::new(),
                error: None,
            });
        app.apply_run_event(RunEvent::Status(AgentStatus::Working));
        app.apply_run_event(RunEvent::SteerRejected {
            id: "steer-1".to_owned(),
            error: HarnessError::Timeout,
        });

        let session = app.conversation.focused_session().expect("thread is open");
        assert_eq!(
            session.pending_steers[0].error.as_deref(),
            Some("The agent did not respond in time.")
        );
        assert_eq!(session.status, Some(AgentStatus::Working));
    }

    #[test]
    fn assistant_deltas_append_and_final_message_replaces_the_streamed_text() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "item-1".into(),
            delta: "partial".to_owned(),
        });
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "item-1".into(),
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
            item_id: "item-1".into(),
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

    #[test]
    fn thread_id_changed_preserves_unread_for_same_id_and_migrates_for_new_id() {
        let mut app = conversation_app();
        let original = test_thread();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(app.conversation.thread_has_unread_completion(&original));

        app.apply_run_event(RunEvent::ThreadIdChanged(original.id.clone()));
        assert!(app.conversation.thread_has_unread_completion(&original));

        let renamed = HarnessThread {
            id: "persisted-thread".to_owned(),
            ..original.clone()
        };
        app.apply_run_event(RunEvent::ThreadIdChanged(renamed.id.clone()));
        assert!(!app.conversation.thread_has_unread_completion(&original));
        assert!(app.conversation.thread_has_unread_completion(&renamed));
    }

    #[test]
    fn loading_a_thread_applies_the_harness_title() {
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        let mut thread = test_thread();
        thread.name = None;

        app.open_loaded_thread(
            thread,
            LoadedThread {
                title: Some("Named by the harness".to_owned()),
                ..Default::default()
            },
        );

        let session = app.conversation.focused_session().expect("thread is open");
        assert_eq!(
            session.current_thread.as_ref().unwrap().title(),
            "Named by the harness"
        );
        assert_eq!(
            app.threads
                .items
                .iter()
                .map(|thread| thread.title())
                .collect::<Vec<_>>(),
            ["Named by the harness"]
        );
    }

    #[test]
    fn run_can_name_the_thread_and_clear_the_name_again() {
        let mut app = conversation_app();
        assert!(app.threads.items.iter().all(|thread| thread.name.is_none()));

        app.apply_run_event(RunEvent::ThreadTitleChanged(Some(
            "Named by the agent".to_owned(),
        )));

        let session = app.conversation.focused_session().expect("thread is open");
        assert_eq!(
            session.current_thread.as_ref().unwrap().name.as_deref(),
            Some("Named by the agent")
        );
        assert_eq!(
            app.threads
                .items
                .iter()
                .find(|thread| thread.name.is_some())
                .map(|thread| thread.title()),
            Some("Named by the agent")
        );

        app.apply_run_event(RunEvent::ThreadTitleChanged(None));
        let session = app.conversation.focused_session().expect("thread is open");
        assert!(session.current_thread.as_ref().unwrap().name.is_none());
        assert_eq!(session.current_thread.as_ref().unwrap().title(), "Untitled");
    }

    #[tokio::test]
    async fn prompt_submission_rejects_missing_threads_empty_text_and_overlapping_runs() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        assert_eq!(
            app.submit_prompt("hello".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Ignored
        );
        assert!(app.conversation.focused_session().is_none());

        app.conversation
            .open(test_thread(), LoadedThread::default());
        assert_eq!(
            app.submit_prompt(" \n ".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Ignored
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
        assert!(harness.started_prompts.lock().unwrap().is_empty());

        assert!(matches!(
            app.submit_prompt("  hello\nworld  ".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Sent { .. }
        ));
        assert!(
            app.submit_prompt("second".to_owned(), Vec::new(), &harness)
                .await
                .is_err()
        );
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
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }
        app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "cargo test".to_owned(),
            can_allow_for_session: false,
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
            .await
            .unwrap();
        assert!(commands.try_recv().is_err());
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .len(),
            1
        );

        app.respond_to_approval("approval-1".to_owned(), ApprovalDecision::Deny)
            .await
            .unwrap();
        let Ok(SessionCommand::Approval(response)) = commands.try_recv() else {
            panic!("expected Approval command");
        };
        assert_eq!(response.id, "approval-1");
        assert_eq!(response.decision, ApprovalDecision::Deny);
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .is_empty()
        );

        app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-2".to_owned(),
            description: "cargo clippy".to_owned(),
            can_allow_for_session: true,
        }));
        app.respond_to_approval("approval-2".to_owned(), ApprovalDecision::AllowForSession)
            .await
            .unwrap();
        let Ok(SessionCommand::Approval(response)) = commands.try_recv() else {
            panic!("expected Approval command");
        };
        assert_eq!(response.id, "approval-2");
        assert_eq!(response.decision, ApprovalDecision::AllowForSession);
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .is_empty()
        );

        assert!(app.cancel_run());
        assert!(matches!(
            commands.try_recv(),
            Ok(SessionCommand::CancelTurn)
        ));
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
        let session = app.conversation.focused_session().expect("thread is open");
        assert!(session.status.is_none());
        assert_eq!(
            session.transcript.last().map(|entry| &entry.content),
            Some(&TranscriptContent::System {
                text: "Cancelled".to_owned(),
            })
        );
        assert!(!app.cancel_run());
    }

    #[tokio::test]
    async fn subsequent_turns_do_not_merge_into_previous_transcript_entries_with_same_id() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.conversation.open(
            test_thread(),
            LoadedThread {
                messages: vec![
                    ThreadMessage {
                        id: "user-1".into(),
                        content: ThreadMessageContent::User {
                            text: "Saved prompt".to_owned(),
                            images: Vec::new(),
                        },
                    },
                    ThreadMessage {
                        id: "assistant-1".into(),
                        content: ThreadMessageContent::Assistant {
                            text: "Saved reply".to_owned(),
                        },
                    },
                ],
                ..Default::default()
            },
        );

        assert!(matches!(
            app.submit_prompt("Turn 1".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Sent { .. }
        ));
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "assistant-1".into(),
            delta: "First ".to_owned(),
        });
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "assistant-1".into(),
            delta: "reply".to_owned(),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));

        assert!(matches!(
            app.submit_prompt("Turn 2".to_owned(), Vec::new(), &harness)
                .await
                .unwrap(),
            PromptSubmission::Sent { .. }
        ));
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "assistant-1".into(),
            delta: "Second reply".to_owned(),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));

        let transcript = &app
            .conversation
            .focused_session()
            .expect("thread is open")
            .transcript;
        assert_eq!(transcript.len(), 6);
        assert_eq!(transcript[0].primary_text(), "Saved prompt");
        assert_eq!(transcript[1].primary_text(), "Saved reply");
        assert_eq!(transcript[2].primary_text(), "Turn 1");
        assert_eq!(transcript[3].primary_text(), "First reply");
        assert_eq!(transcript[4].primary_text(), "Turn 2");
        assert_eq!(transcript[5].primary_text(), "Second reply");
    }

    #[tokio::test]
    async fn stopped_turn_clears_running_status_even_without_tool_completion() {
        for outcome in [
            RunOutcome::Failed(HarnessError::Other("Authentication required".to_owned())),
            RunOutcome::Cancelled,
        ] {
            let mut app = conversation_app();
            let thread = test_thread();
            let harness = TestHarness::default();
            app.submit_prompt("Run a tool".to_owned(), Vec::new(), &harness)
                .await
                .unwrap();
            app.apply_run_event(RunEvent::Activity {
                item_id: "tool-1".into(),
                activity: AgentActivity {
                    status: Some(ActivityStatus::Running),
                    kind: AgentActivityKind::CommandExecution {
                        command: "cargo test".to_owned(),
                        display_command: None,
                        output: None,
                        exit_code: None,
                    },
                },
            });
            assert_eq!(app.conversation.thread_state(&thread), ThreadState::Running);

            app.apply_run_event(RunEvent::Finished(outcome));
            assert_eq!(app.conversation.thread_state(&thread), ThreadState::Unread);
            app.conversation.mark_focused_completion_seen();
            assert_eq!(app.conversation.thread_state(&thread), ThreadState::Idle);

            app.submit_prompt("Try again".to_owned(), Vec::new(), &harness)
                .await
                .unwrap();
            assert_eq!(app.conversation.thread_state(&thread), ThreadState::Running);
            app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
            assert_eq!(app.conversation.thread_state(&thread), ThreadState::Unread);
        }
    }

    #[tokio::test]
    async fn background_activity_keeps_running_status_and_updates_in_place_after_end_turn() {
        let mut app = conversation_app();
        let thread = test_thread();
        let (event_tx, event_rx) = mpsc::channel(16);
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        {
            let session = app
                .conversation
                .focused_session_mut()
                .expect("thread is open");
            session.session = SessionState::InTurn(SessionHandle::new(
                event_rx,
                cmd_tx,
                CancellationToken::new(),
            ));
        }

        app.apply_run_event(RunEvent::Activity {
            item_id: "tool-1".into(),
            activity: AgentActivity {
                status: Some(t2code_harness::ActivityStatus::Running),
                kind: AgentActivityKind::CommandExecution {
                    command: "cargo test".to_owned(),
                    display_command: None,
                    output: None,
                    exit_code: None,
                },
            },
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));

        {
            let session = app.conversation.focused_session().expect("thread is open");
            assert!(!session.has_active_turn());
            assert_eq!(session.status, Some(AgentStatus::RunningInBackground));
            assert!(app.conversation.thread_is_running(&thread));
        }

        event_tx
            .send(RunEvent::Activity {
                item_id: "tool-1".into(),
                activity: AgentActivity {
                    status: Some(t2code_harness::ActivityStatus::Completed),
                    kind: AgentActivityKind::CommandExecution {
                        command: "cargo test".to_owned(),
                        display_command: None,
                        output: Some("ok".to_owned()),
                        exit_code: Some(0),
                    },
                },
            })
            .await
            .unwrap();
        event_tx
            .send(RunEvent::AssistantTextDelta {
                item_id: "bg-msg-1".into(),
                delta: "All tests passed.".to_owned(),
            })
            .await
            .unwrap();

        let update = app.next_run_event().await.expect("background activity");
        app.apply_session_run_update(update.session_id, update.event);
        let update = app.next_run_event().await.expect("background message");
        app.apply_session_run_update(update.session_id, update.event);

        let session = app.conversation.focused_session().expect("thread is open");
        assert_eq!(session.status, None);
        assert!(!app.conversation.thread_is_running(&thread));
        assert_eq!(session.transcript.len(), 2);
        assert!(matches!(
            &session.transcript[0].content,
            TranscriptContent::Activity(AgentActivity {
                status: Some(t2code_harness::ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    output: Some(output),
                    exit_code: Some(0),
                    ..
                },
            }) if output == "ok"
        ));
        assert_eq!(session.transcript[1].primary_text(), "All tests passed.");
    }

    #[test]
    fn removing_replaced_activity_clears_background_status() {
        use t2code_harness::ActivityStatus;

        let mut app = conversation_app();
        let thread = test_thread();
        let (_events, event_rx) = mpsc::channel(1);
        let (cmd_tx, _commands) = mpsc::unbounded_channel();
        app.conversation.focused_session_mut().unwrap().session = SessionState::InTurn(
            SessionHandle::new(event_rx, cmd_tx, CancellationToken::new()),
        );
        let activity = |status| AgentActivity {
            status: Some(status),
            kind: AgentActivityKind::ToolCall {
                name: "Edit".to_owned(),
                input: serde_json::Value::Null,
                output: None,
            },
        };
        app.apply_run_event(RunEvent::Activity {
            item_id: "edit-1".into(),
            activity: activity(ActivityStatus::Running),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        assert!(app.conversation.thread_is_running(&thread));
        app.apply_run_event(RunEvent::Activity {
            item_id: "edit-1:file:src/lib.rs".into(),
            activity: activity(ActivityStatus::Completed),
        });
        app.apply_run_event(RunEvent::ActivityRemoved {
            item_id: "edit-1".into(),
        });

        let session = app.conversation.focused_session().unwrap();
        assert_eq!(session.status, None);
        assert!(!app.conversation.thread_is_running(&thread));
        assert_eq!(session.transcript.len(), 1);
        assert_eq!(session.transcript[0].id.as_str(), "edit-1:file:src/lib.rs");
    }

    #[test]
    fn activity_removed_removes_most_recent_matching_activity() {
        let mut app = App::new(std::env::temp_dir(), crate::Config::default());
        app.conversation.open(
            test_thread(),
            LoadedThread {
                messages: vec![
                    ThreadMessage {
                        id: "user-1".into(),
                        content: ThreadMessageContent::User {
                            text: "first turn".to_owned(),
                            images: Vec::new(),
                        },
                    },
                    ThreadMessage {
                        id: "tool-1".into(),
                        content: ThreadMessageContent::Activity(AgentActivity {
                            status: Some(ActivityStatus::Completed),
                            kind: AgentActivityKind::ToolCall {
                                name: "Read".to_owned(),
                                input: serde_json::Value::Null,
                                output: Some("turn 1".to_owned()),
                            },
                        }),
                    },
                    ThreadMessage {
                        id: "user-2".into(),
                        content: ThreadMessageContent::User {
                            text: "second turn".to_owned(),
                            images: Vec::new(),
                        },
                    },
                    ThreadMessage {
                        id: "tool-1".into(),
                        content: ThreadMessageContent::Activity(AgentActivity {
                            status: Some(ActivityStatus::Running),
                            kind: AgentActivityKind::ToolCall {
                                name: "Edit".to_owned(),
                                input: serde_json::Value::Null,
                                output: Some("turn 2".to_owned()),
                            },
                        }),
                    },
                ],
                ..Default::default()
            },
        );

        app.apply_run_event(RunEvent::ActivityRemoved {
            item_id: "tool-1".into(),
        });

        let session = app.conversation.focused_session().unwrap();
        assert_eq!(session.transcript.len(), 3);
        assert_eq!(session.transcript[0].primary_text(), "first turn");
        assert!(matches!(
            &session.transcript[1].content,
            TranscriptContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::ToolCall {
                    name,
                    output: Some(output),
                    ..
                },
            }) if name == "Read" && output == "turn 1"
        ));
        assert_eq!(session.transcript[2].primary_text(), "second turn");
    }

    #[tokio::test]
    async fn send_failure_returns_send_failed_and_appends_error_to_transcript() {
        struct StartFailingHarness(TestHarness);

        #[async_trait::async_trait]
        impl t2code_harness::Harness for StartFailingHarness {
            fn id(&self) -> &HarnessId {
                self.0.id()
            }

            fn display_name(&self) -> &str {
                self.0.display_name()
            }

            async fn list_threads(
                &self,
                working_dir: &std::path::Path,
            ) -> anyhow::Result<Vec<HarnessThread>> {
                self.0.list_threads(working_dir).await
            }

            async fn create_thread(
                &self,
                working_dir: &std::path::Path,
                settings: &t2code_harness::ModelSettings,
                permission_mode: t2code_harness::PermissionMode,
            ) -> anyhow::Result<HarnessThread> {
                self.0
                    .create_thread(working_dir, settings, permission_mode)
                    .await
            }

            async fn archive_thread(
                &self,
                working_dir: &std::path::Path,
                thread_id: &str,
            ) -> anyhow::Result<()> {
                self.0.archive_thread(working_dir, thread_id).await
            }

            async fn load_thread(
                &self,
                working_dir: &std::path::Path,
                thread_id: &str,
            ) -> anyhow::Result<LoadedThread> {
                self.0.load_thread(working_dir, thread_id).await
            }

            async fn list_models(
                &self,
                working_dir: &std::path::Path,
            ) -> anyhow::Result<t2code_harness::ModelCatalog> {
                self.0.list_models(working_dir).await
            }

            async fn open_session(
                &self,
                _working_dir: &std::path::Path,
                _thread_id: &str,
            ) -> anyhow::Result<SessionHandle> {
                Err(anyhow::anyhow!("start failed"))
            }

            async fn shutdown(&self) {
                self.0.shutdown().await
            }
        }

        let harness = StartFailingHarness(TestHarness::default());
        let mut app = conversation_app();
        let submission = app
            .submit_prompt("hello".to_owned(), Vec::new(), &harness)
            .await
            .unwrap();
        let PromptSubmission::SendFailed { entry_id } = submission else {
            panic!("expected SendFailed, got {submission:?}");
        };

        let session = app.conversation.focused_session().expect("thread is open");
        assert!(!session.has_active_turn());
        assert!(session.status.is_none());
        assert_eq!(session.transcript.len(), 2);
        assert_eq!(session.transcript[0].id, entry_id);
        assert_eq!(session.transcript[0].primary_text(), "hello");
        assert_eq!(
            session.transcript[1].content,
            TranscriptContent::Error {
                text: "start failed".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn send_prompt_failure_closes_newly_opened_session() {
        use std::sync::{Arc, Mutex};

        struct PromptFailingHarness {
            inner: TestHarness,
            commands_seen: Arc<Mutex<Vec<&'static str>>>,
        }

        #[async_trait::async_trait]
        impl t2code_harness::Harness for PromptFailingHarness {
            fn id(&self) -> &t2code_harness::HarnessId {
                self.inner.id()
            }

            fn display_name(&self) -> &str {
                self.inner.display_name()
            }

            async fn list_threads(
                &self,
                working_dir: &std::path::Path,
            ) -> anyhow::Result<Vec<HarnessThread>> {
                self.inner.list_threads(working_dir).await
            }

            async fn create_thread(
                &self,
                working_dir: &std::path::Path,
                settings: &t2code_harness::ModelSettings,
                permission_mode: t2code_harness::PermissionMode,
            ) -> anyhow::Result<HarnessThread> {
                self.inner
                    .create_thread(working_dir, settings, permission_mode)
                    .await
            }

            async fn archive_thread(
                &self,
                working_dir: &std::path::Path,
                thread_id: &str,
            ) -> anyhow::Result<()> {
                self.inner.archive_thread(working_dir, thread_id).await
            }

            async fn load_thread(
                &self,
                working_dir: &std::path::Path,
                thread_id: &str,
            ) -> anyhow::Result<LoadedThread> {
                self.inner.load_thread(working_dir, thread_id).await
            }

            async fn list_models(
                &self,
                working_dir: &std::path::Path,
            ) -> anyhow::Result<t2code_harness::ModelCatalog> {
                self.inner.list_models(working_dir).await
            }

            async fn open_session(
                &self,
                _working_dir: &std::path::Path,
                _thread_id: &str,
            ) -> anyhow::Result<SessionHandle> {
                let (event_tx, events) = mpsc::channel(1);
                let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
                let shutdown = CancellationToken::new();
                let task_shutdown = shutdown.clone();
                let commands_seen = Arc::clone(&self.commands_seen);
                tokio::spawn(async move {
                    let _keep_events_open = event_tx;
                    loop {
                        tokio::select! {
                            _ = task_shutdown.cancelled() => break,
                            command = cmd_rx.recv() => match command {
                                Some(SessionCommand::Prompt { ack, .. }) => {
                                    commands_seen.lock().unwrap().push("prompt");
                                    let _ = ack.send(Err(anyhow::anyhow!("prompt failed")));
                                }
                                Some(SessionCommand::Close { done }) => {
                                    commands_seen.lock().unwrap().push("close");
                                    let _ = done.send(());
                                    break;
                                }
                                Some(_) => {}
                                None => break,
                            }
                        }
                    }
                });
                Ok(SessionHandle::new(events, cmd_tx, shutdown))
            }

            async fn shutdown(&self) {
                self.inner.shutdown().await
            }
        }

        let commands_seen = Arc::new(Mutex::new(Vec::new()));
        let harness = PromptFailingHarness {
            inner: TestHarness::default(),
            commands_seen: Arc::clone(&commands_seen),
        };
        let mut app = conversation_app();
        let submission = app
            .submit_prompt("hello".to_owned(), Vec::new(), &harness)
            .await
            .unwrap();
        let PromptSubmission::SendFailed { entry_id } = submission else {
            panic!("expected SendFailed, got {submission:?}");
        };

        assert_eq!(*commands_seen.lock().unwrap(), vec!["prompt", "close"]);
        let session = app.conversation.focused_session().expect("thread is open");
        assert!(!session.has_active_turn());
        assert!(session.status.is_none());
        assert_eq!(session.transcript.len(), 2);
        assert_eq!(session.transcript[0].id, entry_id);
        assert_eq!(
            session.transcript[1].content,
            TranscriptContent::Error {
                text: "prompt failed".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn elicitation_lifecycle_tracks_waiting_status_and_responses() {
        use t2code_harness::{
            ElicitationAction, ElicitationForm, ElicitationMode, ElicitationRequest,
        };
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        let mut app = conversation_app();
        let (_events, events) = mpsc::channel(1);
        let (commands, mut responses) = mpsc::unbounded_channel();
        app.conversation.focused_session_mut().unwrap().session = SessionState::InTurn(
            SessionHandle::new(events, commands, CancellationToken::new()),
        );

        let request = ElicitationRequest {
            blocks_turn: true,
            id: "elicit-1".to_owned(),
            message: "Pick a branch".to_owned(),
            mode: ElicitationMode::Form(ElicitationForm {
                custom_answers: Default::default(),
                title: None,
                description: None,
                fields: Vec::new(),
            }),
        };
        app.apply_run_event(RunEvent::ElicitationRequired(ElicitationRequest {
            blocks_turn: false,
            id: "async-question".to_owned(),
            ..request.clone()
        }));
        let session = app.conversation.focused_session().unwrap();
        assert_eq!(session.status, Some(AgentStatus::Working));
        assert!(session.status.as_ref().unwrap().show_spinner());
        assert_eq!(session.elicitations.len(), 1);
        assert!(
            !app.conversation
                .thread_is_waiting_for_input(session.current_thread.as_ref().unwrap())
        );

        app.apply_run_event(RunEvent::ElicitationResolved {
            id: "async-question".to_owned(),
        });
        let text = "VS Code".to_owned();
        app.apply_run_event(RunEvent::UserMessage {
            text: text.clone(),
            images: Vec::new(),
        });
        let entry = app
            .conversation
            .focused_session()
            .unwrap()
            .transcript
            .last()
            .unwrap();
        assert_eq!(
            entry.content,
            TranscriptContent::User {
                text,
                images: Vec::new()
            }
        );
        app.apply_run_event(RunEvent::ElicitationRequired(request));
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::WaitingForInput)
        );
        assert!(!AgentStatus::WaitingForInput.show_spinner());

        app.respond_to_elicitation("elicit-1".to_owned(), ElicitationAction::Decline)
            .await
            .unwrap();
        let Ok(SessionCommand::Elicitation(response)) = responses.try_recv() else {
            panic!("expected an elicitation response");
        };
        assert_eq!(response.id, "elicit-1");
        assert_eq!(response.action, ElicitationAction::Decline);
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .elicitations
                .is_empty()
        );
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .status
                .as_ref(),
            Some(&AgentStatus::Working)
        );
    }

    #[tokio::test]
    async fn submit_prompt_propagates_session_permission_mode_and_runtime_override() {
        let default_harness = TestHarness::default();
        let mut default_app = App::new(std::env::temp_dir(), crate::Config::default());
        default_app
            .conversation
            .open(test_thread(), LoadedThread::default());
        assert_eq!(default_app.focused_permission_mode(), PermissionMode::Auto);
        default_app
            .submit_prompt("hello".to_owned(), Vec::new(), &default_harness)
            .await
            .unwrap();
        assert_eq!(
            *default_harness.started_permission_modes.lock().unwrap(),
            vec![PermissionMode::Auto]
        );

        default_app.apply_run_event(RunEvent::Finished(t2code_harness::RunOutcome::Succeeded));
        default_app.set_focused_permission_mode(PermissionMode::ReadOnly);
        assert_eq!(
            default_app.focused_permission_mode(),
            PermissionMode::ReadOnly
        );
        assert_eq!(default_app.config().permission_mode, PermissionMode::Auto);
        default_app
            .submit_prompt("second".to_owned(), Vec::new(), &default_harness)
            .await
            .unwrap();
        assert_eq!(
            *default_harness.started_permission_modes.lock().unwrap(),
            vec![PermissionMode::Auto, PermissionMode::ReadOnly]
        );

        let full_access_harness = TestHarness::default();
        let mut full_access_app = App::new(
            std::env::temp_dir(),
            crate::Config {
                permission_mode: PermissionMode::FullAccess,
                ..crate::Config::default()
            },
        );
        full_access_app
            .conversation
            .open(test_thread(), LoadedThread::default());
        assert_eq!(
            full_access_app.focused_permission_mode(),
            PermissionMode::FullAccess
        );
        full_access_app
            .submit_prompt("hello".to_owned(), Vec::new(), &full_access_harness)
            .await
            .unwrap();
        assert_eq!(
            *full_access_harness.started_permission_modes.lock().unwrap(),
            vec![PermissionMode::FullAccess]
        );
    }

    fn idle_waiting_session_app(
        wait_for_approval: bool,
    ) -> (
        App,
        mpsc::Sender<RunEvent>,
        mpsc::UnboundedReceiver<SessionCommand>,
    ) {
        use t2code_harness::{ElicitationForm, ElicitationMode, ElicitationRequest};

        let mut app = conversation_app();
        let (events_tx, events_rx) = mpsc::channel(1);
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        app.conversation.focused_session_mut().unwrap().session = SessionState::Idle(
            SessionHandle::new(events_rx, commands_tx, CancellationToken::new()),
        );

        if wait_for_approval {
            app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
                id: "bg-approval".to_owned(),
                description: "Approve background work".to_owned(),
                can_allow_for_session: false,
            }));
            assert_eq!(
                app.conversation.focused_session().unwrap().status,
                Some(AgentStatus::WaitingForApproval)
            );
        } else {
            app.apply_run_event(RunEvent::ElicitationRequired(ElicitationRequest {
                blocks_turn: true,
                id: "bg-elicit".to_owned(),
                message: "Pick a branch".to_owned(),
                mode: ElicitationMode::Form(ElicitationForm {
                    custom_answers: Default::default(),
                    title: None,
                    description: None,
                    fields: Vec::new(),
                }),
            }));
            assert_eq!(
                app.conversation.focused_session().unwrap().status,
                Some(AgentStatus::WaitingForInput)
            );
        }

        (app, events_tx, commands_rx)
    }

    #[tokio::test]
    async fn disconnecting_idle_session_clears_waiting_status() {
        for wait_for_approval in [true, false] {
            let (mut app, events_tx, _commands_rx) = idle_waiting_session_app(wait_for_approval);
            drop(events_tx);
            assert!(futures_util::FutureExt::now_or_never(app.next_run_event()).is_none());

            let session = app.conversation.focused_session().unwrap();
            assert!(!session.session.is_connected());
            assert!(session.approvals.is_empty());
            assert!(session.elicitations.is_empty());
            assert_eq!(session.status, None);
        }
    }

    #[tokio::test]
    async fn closing_idle_session_clears_waiting_status() {
        for wait_for_approval in [true, false] {
            let (mut app, _events_tx, _commands_rx) = idle_waiting_session_app(wait_for_approval);
            app.conversation
                .focused_session_mut()
                .unwrap()
                .close_session()
                .await;

            let session = app.conversation.focused_session().unwrap();
            assert!(!session.session.is_connected());
            assert!(session.approvals.is_empty());
            assert!(session.elicitations.is_empty());
            assert_eq!(session.status, None);
        }
    }

    #[test]
    fn opening_connected_idle_session_preserves_handle_and_background_activity() {
        let thread_a = test_thread();
        let thread_b = HarnessThread {
            id: "thread-2".to_owned(),
            ..test_thread()
        };
        let mut conversation = Conversation::new(PermissionMode::Auto);
        conversation.open(thread_a.clone(), LoadedThread::default());
        let session_a_id = conversation.focused_id().unwrap();

        let (event_tx, event_rx) = mpsc::channel(4);
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        {
            let session = conversation.focused_session_mut().unwrap();
            session.session = SessionState::InTurn(SessionHandle::new(
                event_rx,
                cmd_tx,
                CancellationToken::new(),
            ));
            session.apply_run_event(RunEvent::Activity {
                item_id: "tool-1".into(),
                activity: AgentActivity {
                    status: Some(ActivityStatus::Running),
                    kind: AgentActivityKind::CommandExecution {
                        command: "cargo test".to_owned(),
                        display_command: None,
                        output: None,
                        exit_code: None,
                    },
                },
            });
            session.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        }

        conversation.open(thread_b, LoadedThread::default());
        assert_ne!(conversation.focused_id(), Some(session_a_id));

        let stale_reload = LoadedThread {
            messages: vec![ThreadMessage {
                id: "saved-1".into(),
                content: ThreadMessageContent::Assistant {
                    text: "Stale saved reply".to_owned(),
                },
            }],
            ..Default::default()
        };
        conversation.open(thread_a.clone(), stale_reload.clone());

        assert_eq!(conversation.focused_id(), Some(session_a_id));
        let session = conversation.focused_session().unwrap();
        assert!(matches!(session.session, SessionState::Idle(_)));
        assert!(!event_tx.is_closed());
        assert!(session.is_running());
        assert!(conversation.thread_is_running(&thread_a));
        assert_eq!(session.status, Some(AgentStatus::RunningInBackground));
        assert_eq!(session.transcript.len(), 1);
        assert_eq!(session.transcript[0].id.as_str(), "tool-1");

        // Complete the background activity so the session is Idle and not running, then reopen.
        conversation
            .focused_session_mut()
            .unwrap()
            .apply_run_event(RunEvent::Activity {
                item_id: "tool-1".into(),
                activity: AgentActivity {
                    status: Some(ActivityStatus::Completed),
                    kind: AgentActivityKind::CommandExecution {
                        command: "cargo test".to_owned(),
                        display_command: None,
                        output: Some("ok".to_owned()),
                        exit_code: Some(0),
                    },
                },
            });
        assert!(!conversation.thread_is_running(&thread_a));

        conversation.open(thread_a, stale_reload);
        let session = conversation.focused_session().unwrap();
        assert!(matches!(session.session, SessionState::Idle(_)));
        assert!(!event_tx.is_closed());
        assert_eq!(session.transcript.len(), 1);
        assert_eq!(session.transcript[0].id.as_str(), "tool-1");
    }

    #[test]
    fn opening_disconnected_session_reloads_transcript() {
        let thread_a = test_thread();
        let thread_b = HarnessThread {
            id: "thread-2".to_owned(),
            ..test_thread()
        };
        let mut conversation = Conversation::new(PermissionMode::Auto);
        conversation.open(thread_a.clone(), LoadedThread::default());
        let session_a_id = conversation.focused_id().unwrap();
        conversation.open(thread_b, LoadedThread::default());

        conversation.open(
            thread_a,
            LoadedThread {
                messages: vec![ThreadMessage {
                    id: "reloaded-1".into(),
                    content: ThreadMessageContent::Assistant {
                        text: "Reloaded reply".to_owned(),
                    },
                }],
                ..Default::default()
            },
        );

        assert_eq!(conversation.focused_id(), Some(session_a_id));
        let session = conversation.focused_session().unwrap();
        assert!(!session.session.is_connected());
        assert_eq!(session.transcript.len(), 1);
        assert_eq!(session.transcript[0].id.as_str(), "reloaded-1");
        assert_eq!(session.transcript[0].primary_text(), "Reloaded reply");
    }
}
