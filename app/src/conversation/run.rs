use futures_util::{
    StreamExt,
    future::{Either, pending},
    stream::FuturesUnordered,
};
use t2code_harness::{AgentStatus, ApprovalDecision, HarnessSet, PromptImage, RunEvent};

use super::{RunUpdate, SessionId};
use crate::App;

enum EventSource {
    ActiveRun,
    BackgroundSession,
}

impl App {
    pub async fn next_run_event(&mut self) -> Option<RunUpdate> {
        loop {
            let mut runs = FuturesUnordered::new();
            for (session_id, session) in &mut self.conversation.sessions {
                let session_id = *session_id;
                if let Some(run) = session.active_run.as_mut() {
                    runs.push(Either::Left(async move {
                        (session_id, EventSource::ActiveRun, run.next_event().await)
                    }));
                } else if let Some(background) = session.background_events.as_mut() {
                    runs.push(Either::Right(async move {
                        (
                            session_id,
                            EventSource::BackgroundSession,
                            background.next_event().await,
                        )
                    }));
                }
            }
            if runs.is_empty() {
                return pending().await;
            }
            let (session_id, source, event) = runs.next().await?;
            drop(runs);
            if matches!(source, EventSource::BackgroundSession) && event.is_none() {
                if let Some(session) = self.conversation.session_mut(session_id) {
                    session.background_disconnected();
                }
                continue;
            }
            let update = RunUpdate { session_id, event };
            if self.config.auto_approve_requests
                && let Some(RunEvent::ApprovalRequired(request)) = &update.event
                && let Some(session) = self.conversation.session_mut(session_id)
            {
                let approved = match source {
                    EventSource::ActiveRun => {
                        if let Some(run) = &session.active_run {
                            run.respond(request.id.clone(), ApprovalDecision::Allow)
                                .await
                                .is_ok()
                        } else {
                            false
                        }
                    }
                    EventSource::BackgroundSession => {
                        if let Some(background) = &session.background_events {
                            background
                                .respond(request.id.clone(), ApprovalDecision::Allow)
                                .await
                                .is_ok()
                        } else {
                            false
                        }
                    }
                };
                if approved {
                    continue;
                }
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
        let finished = matches!(event, Some(RunEvent::Finished(_)) | None);
        let post_turn_assistant = session.active_run.is_none()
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
            session.active_run.is_none() && was_running && !session.is_running();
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
            if finished || background_finished || post_turn_assistant {
                self.conversation.unread_threads.set(&thread, true);
            }
        }
    }

    pub async fn shutdown(&mut self) {
        for session in self.conversation.sessions.values_mut() {
            session.background_events = None;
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

    pub async fn shutdown_with_harnesses(&mut self, harnesses: &(impl HarnessSet + ?Sized)) {
        self.shutdown().await;
        let threads = self
            .conversation
            .sessions
            .values()
            .filter_map(|session| session.current_thread.clone())
            .collect::<Vec<_>>();
        for thread in threads {
            let working_dir = thread
                .working_dir
                .clone()
                .unwrap_or_else(|| self.working_dir.clone());
            if let Ok(harness) = harnesses.resolve_harness(Some(&thread.harness_id)) {
                let _ = harness.close_thread(&working_dir, &thread.id).await;
            }
        }
    }

    pub fn apply_run_event(&mut self, event: RunEvent) {
        self.apply_run_update(Some(event));
    }

    /// Returns whether the prompt was accepted for dispatch.
    ///
    /// Follow-ups stay pending until the run reports that the backend accepted them.
    pub async fn submit_prompt(
        &mut self,
        prompt: String,
        images: Vec<PromptImage>,
        harnesses: &(impl HarnessSet + ?Sized),
    ) -> bool {
        let Some(session) = self.conversation.focused_session() else {
            return false;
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
        let harness = match harnesses.resolve_harness(harness_id.as_ref()) {
            Ok(harness) => harness,
            Err(error) => {
                if let Some(session) = self.conversation.focused_session_mut() {
                    session.status = Some(AgentStatus::Error(error.to_string()));
                }
                return false;
            }
        };
        let session = self
            .conversation
            .focused_session_mut()
            .expect("focused session remains available");
        let accepted = session
            .submit_prompt(working_dir, prompt, images, harness)
            .await;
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
