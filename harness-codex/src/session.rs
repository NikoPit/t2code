use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use async_trait::async_trait;
use codex_codes::{
    ApprovalsReviewer, AskForApproval, AsyncClient, CommandExecutionApprovalDecision,
    CommandExecutionRequestApprovalResponse, FileChangeApprovalDecision,
    FileChangeRequestApprovalResponse, RequestId, SandboxMode, ServerMessage, ThreadResumeParams,
    ThreadStartParams, TurnInterruptParams, TurnStartParams, TurnSteerParams, UserInput,
};

use super::events::ApprovalKind;
pub(super) use super::native::{STARTUP_TIMEOUT, connect};
use t2code_harness::{ApprovalDecision, HarnessThread, ModelSettings};

#[derive(Debug)]
pub(super) enum ResumeError {
    NoSavedRollout,
    Failed(anyhow::Error),
}

pub(super) fn thread_params(directory: &Path) -> Result<ThreadStartParams> {
    Ok(ThreadStartParams {
        cwd: Some(
            directory
                .to_str()
                .context("Codex requires a UTF-8 working directory")?
                .to_owned(),
        ),
        ephemeral: Some(false),
        sandbox: Some(SandboxMode::Workspace_write),
        approval_policy: Some(AskForApproval::OnRequest),
        approvals_reviewer: Some(ApprovalsReviewer::User),
        ..Default::default()
    })
}

pub(super) fn configured_thread_params(
    directory: &Path,
    settings: &ModelSettings,
) -> Result<ThreadStartParams> {
    let mut params = thread_params(directory)?;
    params.model = settings.model.clone();
    if let Some(effort) = &settings.reasoning_effort {
        params.config = Some(serde_json::json!({"model_reasoning_effort": effort}));
    }
    Ok(params)
}

pub(super) fn configured_turn_params(
    thread_id: String,
    prompt: String,
    settings: &ModelSettings,
) -> TurnStartParams {
    TurnStartParams {
        thread_id,
        input: vec![UserInput::Text {
            text: prompt,
            text_elements: None,
        }],
        model: settings.model.clone(),
        effort: settings
            .reasoning_effort
            .clone()
            .map(codex_codes::ReasoningEffort),
        ..Default::default()
    }
}

#[async_trait]
pub(super) trait CodexSession: Send {
    async fn begin_thread(&mut self, params: ThreadStartParams) -> Result<HarnessThread>;
    async fn resume_thread(&mut self, thread_id: String) -> std::result::Result<(), ResumeError>;
    async fn begin_turn(&mut self, params: TurnStartParams) -> Result<String>;
    async fn steer_turn(
        &mut self,
        thread_id: String,
        turn_id: String,
        prompt: String,
    ) -> Result<()>;
    async fn next_message(&mut self) -> Result<Option<ServerMessage>>;
    async fn approve(
        &mut self,
        id: RequestId,
        kind: ApprovalKind,
        decision: ApprovalDecision,
    ) -> Result<()>;
    async fn reject_request(&mut self, id: RequestId, code: i64, message: &str) -> Result<()>;
    async fn interrupt(&mut self, turn: &TurnInterruptParams) -> Result<()>;
    async fn shutdown(self: Box<Self>) -> Result<()>;
}

#[async_trait]
impl CodexSession for AsyncClient {
    async fn begin_thread(&mut self, params: ThreadStartParams) -> Result<HarnessThread> {
        let response = AsyncClient::thread_start(self, &params).await?;
        let thread = response.thread;
        Ok(HarnessThread {
            id: thread.id,
            name: thread.name,
            preview: thread.preview,
            working_dir: thread
                .cwd
                .as_str()
                .filter(|cwd| !cwd.is_empty())
                .map(PathBuf::from)
                .or_else(|| params.cwd.map(PathBuf::from)),
            model: thread
                .model
                .filter(|model| !model.trim().is_empty() && model != "unknown")
                .or_else(|| (!response.model.trim().is_empty()).then_some(response.model))
                .unwrap_or_else(|| "unknown".to_owned()),
            reasoning_effort: thread
                .reasoning_effort
                .map(|effort| effort.0)
                .filter(|effort| !effort.trim().is_empty() && effort != "default")
                .or_else(|| {
                    response
                        .reasoning_effort
                        .map(|effort| effort.0)
                        .filter(|effort| !effort.trim().is_empty())
                })
                .unwrap_or_else(|| "default".to_owned()),
        })
    }

    async fn resume_thread(&mut self, thread_id: String) -> std::result::Result<(), ResumeError> {
        let result = AsyncClient::thread_resume(
            self,
            &ThreadResumeParams {
                thread_id,
                ..Default::default()
            },
        )
        .await;
        match result {
            Ok(_) => Ok(()),
            Err(codex_codes::Error::JsonRpc {
                code: -32600,
                message,
                ..
            }) if message.starts_with("no rollout found for thread id ") => {
                Err(ResumeError::NoSavedRollout)
            }
            Err(error) => Err(ResumeError::Failed(error.into())),
        }
    }

    async fn begin_turn(&mut self, params: TurnStartParams) -> Result<String> {
        let turn = AsyncClient::turn_start(self, &params).await?;
        Ok(turn.turn.id)
    }

    async fn steer_turn(
        &mut self,
        thread_id: String,
        turn_id: String,
        prompt: String,
    ) -> Result<()> {
        AsyncClient::turn_steer(
            self,
            &TurnSteerParams {
                expected_turn_id: turn_id,
                input: vec![UserInput::Text {
                    text: prompt,
                    text_elements: None,
                }],
                thread_id,
                ..Default::default()
            },
        )
        .await?;
        Ok(())
    }

    async fn next_message(&mut self) -> Result<Option<ServerMessage>> {
        Ok(AsyncClient::next_message(self).await?)
    }

    async fn approve(
        &mut self,
        id: RequestId,
        kind: ApprovalKind,
        decision: ApprovalDecision,
    ) -> Result<()> {
        match kind {
            ApprovalKind::Command => {
                AsyncClient::respond(
                    self,
                    id,
                    &CommandExecutionRequestApprovalResponse {
                        decision: match decision {
                            ApprovalDecision::Allow => CommandExecutionApprovalDecision::Accept,
                            ApprovalDecision::Deny => CommandExecutionApprovalDecision::Decline,
                        },
                    },
                )
                .await?;
            }
            ApprovalKind::FileChange => {
                AsyncClient::respond(
                    self,
                    id,
                    &FileChangeRequestApprovalResponse {
                        decision: match decision {
                            ApprovalDecision::Allow => FileChangeApprovalDecision::Accept,
                            ApprovalDecision::Deny => FileChangeApprovalDecision::Decline,
                        },
                    },
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn reject_request(&mut self, id: RequestId, code: i64, message: &str) -> Result<()> {
        AsyncClient::respond_error(self, id, code, message).await?;
        Ok(())
    }

    async fn interrupt(&mut self, turn: &TurnInterruptParams) -> Result<()> {
        AsyncClient::turn_interrupt(self, turn).await?;
        Ok(())
    }

    async fn shutdown(self: Box<Self>) -> Result<()> {
        AsyncClient::shutdown(*self).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_model_and_reasoning_reach_thread_and_turn_requests() {
        let settings = ModelSettings {
            model: Some("backend-model".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        };
        let thread = configured_thread_params(Path::new("/workspace"), &settings).unwrap();
        assert_eq!(thread.model.as_deref(), Some("backend-model"));
        assert_eq!(
            thread.config,
            Some(serde_json::json!({"model_reasoning_effort": "high"}))
        );
        let turn = configured_turn_params("saved-thread".to_owned(), "hello".to_owned(), &settings);
        assert_eq!(turn.model.as_deref(), Some("backend-model"));
        assert_eq!(turn.effort.unwrap().0, "high");
        assert_eq!(turn.thread_id, "saved-thread");
    }

    #[tokio::test]
    #[ignore = "requires Codex; creates a persistent test thread but sends no model request"]
    async fn installed_codex_accepts_a_persistent_thread() {
        let directory = tempfile::tempdir().unwrap();
        let mut client = connect(directory.path()).await.unwrap();
        let thread = client
            .thread_start(&thread_params(directory.path()).unwrap())
            .await
            .unwrap();
        assert!(!thread.thread.id.is_empty());
        assert!(!thread.thread.ephemeral);
        client.shutdown().await.unwrap();
    }
}
