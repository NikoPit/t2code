use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::{Engine, prelude::BASE64_STANDARD};
use codex_codes::{
    AppServerBuilder, ApprovalsReviewer, AskForApproval, AsyncClient,
    CommandExecutionApprovalDecision, CommandExecutionRequestApprovalResponse,
    FileChangeApprovalDecision, FileChangeRequestApprovalResponse, RequestId, SandboxMode,
    ServerMessage, ThreadResumeParams, ThreadStartParams, TurnInterruptParams, TurnStartParams,
    TurnSteerParams, UserInput,
};
use tokio::time::timeout;

use super::events::ApprovalKind;
use t2code_harness::{ApprovalDecision, ModelSettings, PromptImage};

pub(super) const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(super) enum ResumeError {
    NoSavedRollout,
    Failed(anyhow::Error),
}

pub(super) fn is_no_saved_rollout(error: &codex_codes::Error) -> bool {
    matches!(
        error,
        codex_codes::Error::JsonRpc {
            code: -32600,
            message,
            ..
        } if message.starts_with("no rollout found for thread id ")
    )
}

pub(super) async fn connect(directory: &Path) -> Result<AsyncClient> {
    let builder = AppServerBuilder::new().working_directory(directory);
    timeout(STARTUP_TIMEOUT, AsyncClient::start_with(builder))
        .await
        .context("Codex startup timed out")?
        .context("could not connect to Codex; check that the CLI is installed and logged in")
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

#[async_trait]
pub(super) trait CodexSession: Send {
    async fn begin_thread(&mut self, params: ThreadStartParams) -> Result<String>;
    async fn resume_thread(&mut self, thread_id: String) -> std::result::Result<(), ResumeError>;
    async fn begin_turn(
        &mut self,
        thread_id: String,
        prompt: String,
        images: Vec<PromptImage>,
        settings: ModelSettings,
    ) -> Result<String>;
    async fn steer_turn(
        &mut self,
        thread_id: String,
        turn_id: String,
        prompt: String,
        images: Vec<PromptImage>,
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
    async fn begin_thread(&mut self, params: ThreadStartParams) -> Result<String> {
        Ok(AsyncClient::thread_start(self, &params).await?.thread.id)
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
            Err(error) if is_no_saved_rollout(&error) => Err(ResumeError::NoSavedRollout),
            Err(error) => Err(ResumeError::Failed(error.into())),
        }
    }

    async fn begin_turn(
        &mut self,
        thread_id: String,
        prompt: String,
        images: Vec<PromptImage>,
        settings: ModelSettings,
    ) -> Result<String> {
        let turn = AsyncClient::turn_start(
            self,
            &TurnStartParams {
                thread_id,
                model: settings.model,
                effort: settings.reasoning_effort.map(codex_codes::ReasoningEffort),
                input: user_input(prompt, images),
                ..Default::default()
            },
        )
        .await?;
        Ok(turn.turn.id)
    }

    async fn steer_turn(
        &mut self,
        thread_id: String,
        turn_id: String,
        prompt: String,
        images: Vec<PromptImage>,
    ) -> Result<()> {
        AsyncClient::turn_steer(
            self,
            &TurnSteerParams {
                expected_turn_id: turn_id,
                input: user_input(prompt, images),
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

fn user_input(prompt: String, images: Vec<PromptImage>) -> Vec<UserInput> {
    let mut input = vec![UserInput::Text {
        text: prompt,
        text_elements: None,
    }];
    input.extend(images.into_iter().map(|image| UserInput::Image {
        detail: None,
        image: codex_codes::UserInputImageReference::Inline {
            url: format!(
                "data:{};base64,{}",
                image.mime_type,
                BASE64_STANDARD.encode(image.data.as_ref())
            ),
        },
    }));
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_only_missing_saved_rollout_errors() {
        for (code, message) in [
            (-32600, "no rollout found for thread id missing"),
            (-32600, "no rollout found for thread id 123"),
        ] {
            let error = codex_codes::Error::JsonRpc {
                code,
                message: message.to_owned(),
                data: None,
            };
            assert!(is_no_saved_rollout(&error));
        }

        for (code, message) in [
            (-32601, "no rollout found for thread id missing"),
            (-32600, "no rollout found for a different resource"),
        ] {
            let error = codex_codes::Error::JsonRpc {
                code,
                message: message.to_owned(),
                data: None,
            };
            assert!(!is_no_saved_rollout(&error));
        }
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
