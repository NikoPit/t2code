use futures_util::future::{join_all, pending, poll_fn};
use std::task::Poll;
use t2code_harness::{
    AgentStatus, ApprovalDecision, ElicitationAction, HarnessSet, PromptImage, RunEvent,
};

use super::{PromptSubmission, RunUpdate, SessionId};
use crate::App;

impl App {
    pub async fn next_run_event(&mut self) -> Option<RunUpdate> {
        loop {
            let has_sessions = self
                .conversation
                .sessions
                .values()
                .any(|session| session.session.handle().is_some());
            if !has_sessions {
                return pending().await;
            }
            let (session_id, event) = poll_fn(|context| {
                for (session_id, session) in &mut self.conversation.sessions {
                    if let Some(handle) = session.session.handle_mut()
                        && let Poll::Ready(event) = handle.poll_next_event(context)
                    {
                        return Poll::Ready(Some((*session_id, event)));
                    }
                }
                Poll::Pending
            })
            .await?;
            if event.is_none()
                && let Some(session) = self.conversation.session_mut(session_id)
                && !session.has_active_turn()
            {
                session.session_closed();
                continue;
            }
            let update = RunUpdate { session_id, event };
            if self.config.auto_approve_requests
                && let Some(RunEvent::ApprovalRequired(request)) = &update.event
                && let Some(session) = self.conversation.session_mut(session_id)
                && let Some(handle) = session.session.handle()
                && handle
                    .respond(request.id.clone(), ApprovalDecision::Allow)
                    .await
                    .is_ok()
            {
                continue;
            }
            return Some(update);
        }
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
        let thread_title_changed = matches!(event, Some(RunEvent::ThreadTitleChanged(_)));
        let new_content = matches!(
            event,
            Some(
                RunEvent::AssistantMessage { .. }
                    | RunEvent::AssistantTextDelta { .. }
                    | RunEvent::Activity { .. }
                    | RunEvent::SteerAccepted { .. }
                    | RunEvent::UserMessage { .. }
            )
        );
        let finished = matches!(event, Some(RunEvent::Finished(_)) | None);
        let post_turn_assistant = !session.has_active_turn()
            && matches!(
                event,
                Some(RunEvent::AssistantMessage { .. } | RunEvent::AssistantTextDelta { .. })
            );
        let was_running = session.is_running();
        let previous_thread = session.current_thread.clone();
        match event {
            Some(event) => session.apply_run_event(event),
            None => session.run_disconnected(),
        }
        let background_finished =
            !session.has_active_turn() && was_running && !session.is_running();
        if thread_id_changed || thread_title_changed {
            self.threads.upsert_session_thread(session);
        } else if new_content {
            self.threads.record_activity(session);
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
            if finished || background_finished || post_turn_assistant {
                self.conversation.unread_threads.set(&thread, true);
            }
        }
    }

    pub async fn shutdown(&mut self, harnesses: &(impl HarnessSet + ?Sized)) {
        for session in self.conversation.sessions.values() {
            if session.has_active_turn()
                && let Some(handle) = session.session.handle()
            {
                handle.cancel_turn();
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
        for session in self.conversation.sessions.values_mut() {
            session.close_session().await;
        }
        join_all(
            harnesses
                .harnesses()
                .into_iter()
                .map(|harness| harness.shutdown()),
        )
        .await;
    }

    pub fn apply_run_event(&mut self, event: RunEvent) {
        self.apply_run_update(Some(event));
    }

    /// Sends a prompt to the focused thread's agent.
    ///
    /// When the agent is idle, this dispatches the prompt as a new turn on the current thread.
    /// When a turn is already active, it steers that turn instead, until the agent confirms it.
    pub async fn submit_prompt(
        &mut self,
        prompt: String,
        images: Vec<PromptImage>,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> anyhow::Result<PromptSubmission> {
        let Some(session) = self.conversation.focused_session() else {
            return Ok(PromptSubmission::Ignored);
        };
        let working_dir = session
            .current_thread
            .as_ref()
            .and_then(|thread| thread.working_dir.clone())
            .unwrap_or_else(|| self.working_dir.clone());
        let harness_id = session
            .current_thread
            .as_ref()
            .map(|thread| thread.harness_id.clone());
        let harness = harnesses.resolve_harness(harness_id.as_ref())?;
        let session = self
            .conversation
            .focused_session_mut()
            .expect("focused session remains available");
        let submission = session
            .submit_prompt(working_dir, prompt, images, harness)
            .await?;
        if submission.entry_id().is_some() {
            self.threads.record_activity(session);
        }
        Ok(submission)
    }

    pub async fn respond_to_approval(
        &mut self,
        id: String,
        decision: ApprovalDecision,
    ) -> anyhow::Result<()> {
        if let Some(session) = self.conversation.focused_session_mut() {
            session.respond_to_approval(id, decision).await?;
        }
        Ok(())
    }

    pub async fn respond_to_elicitation(
        &mut self,
        id: String,
        action: ElicitationAction,
    ) -> anyhow::Result<()> {
        if let Some(session) = self.conversation.focused_session_mut() {
            session.respond_to_elicitation(id, action).await?;
        }
        Ok(())
    }

    /// Requests cancellation of work in the focused session. Returns whether a request was sent.
    pub fn cancel_run(&mut self) -> bool {
        let Some(session) = self.conversation.focused_session_mut() else {
            return false;
        };
        if !session.has_active_turn() && (session.status.is_none() || !session.is_running()) {
            return false;
        }
        let Some(handle) = session.session.handle() else {
            return false;
        };
        if !handle.cancel_turn() {
            return false;
        }
        if session.has_active_turn() {
            session.status = Some(AgentStatus::Cancelling);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use t2code_harness::HarnessRegistry;
    use t2code_harness::test_support::TestHarness;

    use crate::{App, Config};

    #[tokio::test]
    async fn shutdown_closes_open_sessions_and_shuts_down_all_harnesses() {
        let alpha = TestHarness::with_identity("alpha", "Alpha");
        let beta = TestHarness::with_identity("beta", "Beta");
        let alpha_closed = Arc::clone(&alpha.closed_sessions);
        let alpha_shutdowns = Arc::clone(&alpha.shutdown_calls);
        let beta_shutdowns = Arc::clone(&beta.shutdown_calls);
        let harnesses = HarnessRegistry::default().with(alpha).with(beta);

        let mut app = App::new(PathBuf::from("workspace"), Config::default());
        app.create_thread(&harnesses).await.unwrap();
        let thread = app.threads().items[0].clone();
        assert!(
            app.submit_prompt("hello".to_owned(), Vec::new(), &harnesses)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        assert!(
            app.conversation()
                .focused_session()
                .expect("thread is open")
                .session
                .is_connected()
        );

        app.shutdown(&harnesses).await;

        assert!(
            !app.conversation()
                .focused_session()
                .expect("thread remains open")
                .session
                .is_connected()
        );
        assert_eq!(
            alpha_closed.lock().unwrap().as_slice(),
            std::slice::from_ref(&thread.id)
        );
        assert_eq!(alpha_shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(beta_shutdowns.load(Ordering::SeqCst), 1);
    }
}
