//! Codex harness implemented as a thin wrapper over `t2code-harness-acp`.

mod elicitation;

fn codex_client_meta() -> serde_json::Map<String, serde_json::Value> {
    [(
        "jetbrains".to_owned(),
        serde_json::json!({
            "air": {
                "version": 1,
                "capabilities": ["sessionIndex"]
            }
        }),
    )]
    .into_iter()
    .collect()
}

t2code_harness_acp::define_acp_harness! {
    /// Codex exposed through its Agent Client Protocol (ACP) adapter (`codex-acp`).
    pub struct CodexHarness {
        id: "codex",
        display_name: "Codex",
        default_command: "codex-acp",
        default_args: [],
        permission_modes: Some(t2code_harness_acp::PermissionModeConfig {
            config_id: "mode",
            read_only: Some("read-only"),
            auto: Some("auto"),
            full_access: Some("full-access"),
        }),
        hidden_tool_call_id_prefixes: ["guardian_assessment:"],
        elicitation_hooks: t2code_harness_acp::ElicitationHooks {
            request_options: elicitation::request_options,
            reply_text: elicitation::reply_text,
        },
        initialize_meta: codex_client_meta(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use t2code_harness::{Harness, HarnessError, ModelSettings, PermissionMode, PromptInput};
    use t2code_harness_acp::AcpHarness;

    use super::*;

    #[test]
    fn defaults_to_codex_acp_with_codex_identity() {
        let harness = CodexHarness::default();
        assert_eq!(harness.id(), "codex");
        assert_eq!(harness.display_name(), "Codex");
        assert_eq!(harness.acp().config().command(), Path::new("codex-acp"));
        assert!(harness.acp().config().arguments().is_empty());
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = CodexHarness::with_command("npx", ["-y", "@agentclientprotocol/codex-acp"]);
        assert_eq!(harness.id(), "codex");
        assert_eq!(harness.display_name(), "Codex");
        assert_eq!(harness.acp().config().command(), Path::new("npx"));
        assert_eq!(
            harness.acp().config().arguments(),
            &["-y", "@agentclientprotocol/codex-acp"]
        );
    }

    #[test]
    fn delegates_is_installed_to_inner_acp_harness() {
        let dir = tempfile::tempdir().unwrap();
        let missing = CodexHarness::with_command(
            dir.path().join("missing-codex-acp"),
            std::iter::empty::<&str>(),
        );
        assert!(!missing.is_installed());
    }

    #[tokio::test]
    async fn delegates_open_session_to_inner_acp_harness() {
        let dir = tempfile::tempdir().unwrap();
        let missing = CodexHarness::with_command(
            dir.path().join("missing-codex-acp"),
            std::iter::empty::<&str>(),
        );

        let error = missing
            .open_session(dir.path(), "session-1")
            .await
            .err()
            .expect("opening a session must fail when the adapter is missing");

        assert!(HarnessError::is_not_installed(&error));
    }

    #[test]
    fn from_acp_preserves_env_and_applies_codex_identity() {
        let harness = CodexHarness::from_acp(
            AcpHarness::new("/custom/codex-acp")
                .arg("--verbose")
                .env("CODEX_PATH", "/usr/local/bin/codex"),
        );
        assert_eq!(harness.id(), "codex");
        assert_eq!(harness.display_name(), "Codex");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/custom/codex-acp")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("CODEX_PATH")
                .map(String::as_str),
            Some("/usr/local/bin/codex")
        );
    }

    #[tokio::test]
    #[ignore = "requires codex-acp and Codex login; exercises all Harness operations live"]
    async fn live_codex_acp_end_to_end_smoke_test() {
        use t2code_harness::{
            ActivityStatus, AgentActivityKind, AgentStatus, ApprovalDecision, FileChangeKind,
            PromptImage, RunEvent, RunOutcome, ThreadMessageContent,
        };

        let bin = std::env::var("CODEX_ACP_BIN").unwrap_or_else(|_| "codex-acp".to_owned());
        let harness = CodexHarness::with_command(&bin, std::iter::empty::<&str>());
        let dir = tempfile::tempdir().unwrap();
        let note_path = dir.path().join("note.txt");
        std::fs::write(&note_path, "alpha\nbeta\ngamma\n").unwrap();

        // 1. Cold-cache list_threads (BEFORE list_models is ever called)
        let listed_cold = harness.list_threads(dir.path()).await.unwrap();
        eprintln!("cold list_threads OK: {} threads", listed_cold.len());
        for thread in &listed_cold {
            assert_ne!(
                thread.model, "unknown",
                "listed thread {} had unknown model",
                thread.id
            );
            assert_ne!(
                thread.reasoning_effort, "default",
                "listed thread {} had default reasoning_effort",
                thread.id
            );
        }

        // 2. list_models
        let catalog = harness.list_models(dir.path()).await.unwrap();
        assert!(
            !catalog.models.is_empty(),
            "expected non-empty model catalog"
        );
        assert!(catalog.default_settings.model.is_some());
        eprintln!(
            "list_models OK: {} models, default={:?}",
            catalog.models.len(),
            catalog.default_settings
        );

        // 3. Turnless thread lifecycle: create_thread (with model/effort switching + unsupported effort),
        //    load_thread (must return empty), and archive_thread (must succeed cleanly).
        if let Some(alt_model) = catalog.models.last() {
            let alt_settings = ModelSettings {
                model: Some(alt_model.id.clone()),
                reasoning_effort: Some("nonexistent_effort_level".to_owned()),
            };
            let turnless = harness
                .create_thread(dir.path(), &alt_settings, PermissionMode::Auto)
                .await
                .unwrap();
            assert_ne!(turnless.model, "unknown");
            assert_ne!(turnless.reasoning_effort, "default");
            let empty_history = harness.load_thread(dir.path(), &turnless.id).await.unwrap();
            assert!(
                empty_history.messages.is_empty(),
                "expected empty history for turnless thread, got {empty_history:?}"
            );
            harness
                .archive_thread(dir.path(), &turnless.id)
                .await
                .unwrap();
            eprintln!(
                "turnless lifecycle OK: id={} model={} effort={}",
                turnless.id, turnless.model, turnless.reasoning_effort
            );
        }

        // 4. create_thread with explicit model/effort (lowest effort for speed)
        let chosen_model = catalog.models[0].id.clone();
        let chosen_effort = catalog.models[0]
            .reasoning_efforts
            .first()
            .map(|effort| effort.effort.clone());
        let settings = ModelSettings {
            model: Some(chosen_model.clone()),
            reasoning_effort: chosen_effort.clone(),
        };
        let created = harness
            .create_thread(dir.path(), &settings, PermissionMode::Auto)
            .await
            .unwrap();
        assert!(!created.id.is_empty());
        assert_ne!(created.model, "unknown");
        eprintln!(
            "create_thread OK: id={} model={} effort={}",
            created.id, created.model, created.reasoning_effort
        );

        // 5. Turn 1 on brand-new turnless thread (tests session/resume -> session/new fallback + ThreadIdChanged)
        let mut active_thread_id = created.id.clone();
        let mut handle = harness
            .open_session(dir.path(), &active_thread_id)
            .await
            .unwrap();
        handle
            .send_prompt(PromptInput {
                prompt: "Reply with the exact word PONG and nothing else.".to_owned(),
                images: Vec::new(),
                model_settings: settings.clone(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut turn1_text = String::new();
        let mut turn1_outcome = None;
        let mut saw_starting = false;
        let mut saw_working = false;
        while let Some(event) = handle.next_event().await {
            match event {
                RunEvent::Status(AgentStatus::Starting) => saw_starting = true,
                RunEvent::Status(AgentStatus::Working) => saw_working = true,
                RunEvent::ThreadIdChanged(new_id) => {
                    eprintln!("  Turn 1 ThreadIdChanged: {active_thread_id} -> {new_id}");
                    active_thread_id = new_id;
                }
                RunEvent::AssistantTextDelta { delta, .. } => turn1_text.push_str(&delta),
                RunEvent::AssistantMessage { text, .. } => turn1_text = text,
                RunEvent::ApprovalRequired(req) => {
                    handle
                        .respond(req.id, ApprovalDecision::Allow)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(outcome) => {
                    turn1_outcome = Some(outcome);
                    break;
                }
                other => eprintln!("  Turn 1 event: {other:?}"),
            }
        }
        handle.close().await;
        assert!(saw_starting && saw_working);
        assert_eq!(turn1_outcome, Some(RunOutcome::Succeeded));
        assert!(
            turn1_text.to_ascii_uppercase().contains("PONG"),
            "unexpected turn 1 text: {turn1_text:?}"
        );
        eprintln!("Turn 1 OK: {turn1_text:?}");

        // 6. Turn 2 (resume persisted thread, run shell command + apply_patch file edit)
        let mut handle2 = harness
            .open_session(dir.path(), &active_thread_id)
            .await
            .unwrap();
        handle2
            .send_prompt(PromptInput {
                prompt: "Do two things: (1) Run `echo t2code_acp_ok` in the shell. (2) Use apply_patch to edit `note.txt` in the current directory and replace `beta` with `BETA_EDITED`. Then reply with `t2code_acp_ok`."
                    .to_owned(),
                images: Vec::new(),
                model_settings: settings.clone(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut turn2_text = String::new();
        let mut saw_cmd_with_output = false;
        let mut saw_file_change = false;
        let mut turn2_id_changed = false;
        let mut turn2_outcome = None;
        while let Some(event) = handle2.next_event().await {
            match event {
                RunEvent::ThreadIdChanged(_) => turn2_id_changed = true,
                RunEvent::AssistantTextDelta { delta, .. } => turn2_text.push_str(&delta),
                RunEvent::AssistantMessage { text, .. } => turn2_text = text,
                RunEvent::Activity { item_id, activity } => {
                    eprintln!("  Turn 2 activity {item_id:?}: {activity:?}");
                    if activity.status == Some(ActivityStatus::Completed) {
                        match &activity.kind {
                            AgentActivityKind::CommandExecution {
                                output: Some(output),
                                exit_code: Some(0),
                                ..
                            } if output.contains("t2code_acp_ok") => {
                                saw_cmd_with_output = true;
                            }
                            AgentActivityKind::FileChange { changes }
                                if changes.iter().any(|change| {
                                    change.path.ends_with("note.txt")
                                        && change.kind == FileChangeKind::Modified
                                        && change.diff.contains("-beta")
                                        && change.diff.contains("+BETA_EDITED")
                                }) =>
                            {
                                saw_file_change = true;
                            }
                            _ => {}
                        }
                    }
                }
                RunEvent::ApprovalRequired(req) => {
                    eprintln!("  Turn 2 approval: {}", req.description);
                    handle2
                        .respond(req.id, ApprovalDecision::Allow)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(outcome) => {
                    turn2_outcome = Some(outcome);
                    break;
                }
                other => eprintln!("  Turn 2 event: {other:?}"),
            }
        }
        handle2.close().await;
        assert!(
            !turn2_id_changed,
            "resuming a persisted thread should not change its thread ID"
        );
        assert_eq!(turn2_outcome, Some(RunOutcome::Succeeded));
        assert!(
            saw_cmd_with_output,
            "expected completed CommandExecution with stdout and exit_code=0"
        );
        assert!(
            saw_file_change,
            "expected completed FileChange for note.txt"
        );
        assert_eq!(
            std::fs::read_to_string(&note_path).unwrap(),
            "alpha\nBETA_EDITED\ngamma\n"
        );
        assert!(
            turn2_text.contains("t2code_acp_ok"),
            "unexpected turn 2 text: {turn2_text:?}"
        );
        eprintln!("Turn 2 OK: {turn2_text:?}");

        // 7. load_thread replay after Turn 2 (verifies user, assistant, command output+exit, file change)
        let history = harness
            .load_thread(dir.path(), &active_thread_id)
            .await
            .unwrap();
        eprintln!("load_thread OK: {} messages", history.messages.len());
        assert!(
            history
                .messages
                .iter()
                .any(|m| matches!(&m.content, ThreadMessageContent::User { text, .. } if text.contains("PONG"))),
            "history missing Turn 1 user message: {history:?}"
        );
        assert!(
            history.messages.iter().any(|m| matches!(
                &m.content,
                ThreadMessageContent::Activity(activity)
                    if matches!(
                        &activity.kind,
                        AgentActivityKind::CommandExecution {
                            output: Some(output),
                            exit_code: Some(0),
                            ..
                        } if output.contains("t2code_acp_ok")
                    )
            )),
            "replayed history missing CommandExecution with output and exit_code=0: {history:?}"
        );
        assert!(
            history.messages.iter().any(|m| matches!(
                &m.content,
                ThreadMessageContent::Activity(activity)
                    if matches!(
                        &activity.kind,
                        AgentActivityKind::FileChange { changes }
                            if changes.iter().any(|change| {
                                change.path.ends_with("note.txt")
                                    && change.diff.contains("+BETA_EDITED")
                            })
                    )
            )),
            "replayed history missing FileChange for note.txt: {history:?}"
        );

        // 8. Turn 3: Image prompt and mid-turn steering
        // Valid 1x1 red PNG
        const RED_1X1_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut handle3 = harness
            .open_session(dir.path(), &active_thread_id)
            .await
            .unwrap();
        handle3
            .send_prompt(PromptInput {
                prompt:
                    "I attached a 1x1 solid-color image. Reply with its color name in one word."
                        .to_owned(),
                images: vec![PromptImage {
                    mime_type: "image/png".to_owned(),
                    data: RED_1X1_PNG.to_vec().into(),
                }],
                model_settings: settings.clone(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut steer_sent = false;
        let mut steer_accepted = false;
        let mut turn3_text = String::new();
        let mut turn3_outcome = None;
        while let Some(event) = handle3.next_event().await {
            match event {
                RunEvent::Status(AgentStatus::Working) if !steer_sent => {
                    steer_sent = true;
                    handle3
                        .steer(
                            "fu-1".to_owned(),
                            "Use uppercase for the color name.".to_owned(),
                            Vec::new(),
                        )
                        .unwrap();
                }
                RunEvent::SteerAccepted { id, .. } if id == "fu-1" => steer_accepted = true,
                RunEvent::SteerRejected { error, .. } => {
                    panic!("Steering failed: {error}");
                }
                RunEvent::AssistantTextDelta { delta, .. } => turn3_text.push_str(&delta),
                RunEvent::AssistantMessage { text, .. } => turn3_text = text,
                RunEvent::Finished(outcome) => {
                    turn3_outcome = Some(outcome);
                    break;
                }
                _ => {}
            }
        }
        handle3.close().await;
        assert_eq!(turn3_outcome, Some(RunOutcome::Succeeded));
        assert!(steer_accepted, "expected SteerAccepted event");
        assert!(!turn3_text.trim().is_empty());
        eprintln!("Turn 3 (image + steering) OK: {turn3_text:?}");

        // 9. Turn 4: Live cancellation mid-turn
        let mut handle4 = harness
            .open_session(dir.path(), &active_thread_id)
            .await
            .unwrap();
        handle4
            .send_prompt(PromptInput {
                prompt: "Run `sleep 30` in the shell and then reply DONE.".to_owned(),
                images: Vec::new(),
                model_settings: settings.clone(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut cancelled_sent = false;
        let mut turn4_outcome = None;
        while let Some(event) = handle4.next_event().await {
            match event {
                RunEvent::Status(AgentStatus::Working) | RunEvent::Activity { .. }
                    if !cancelled_sent =>
                {
                    cancelled_sent = true;
                    handle4.cancel_turn();
                }
                RunEvent::Finished(outcome) => {
                    turn4_outcome = Some(outcome);
                    break;
                }
                _ => {}
            }
        }
        handle4.close().await;
        assert_eq!(turn4_outcome, Some(RunOutcome::Cancelled));
        eprintln!("Turn 4 (live cancel) OK");

        // 10. archive_thread cleanup & verify removal from list_threads
        harness
            .archive_thread(dir.path(), &active_thread_id)
            .await
            .unwrap();
        let after_archive = harness.list_threads(dir.path()).await.unwrap();
        assert!(
            !after_archive.iter().any(|t| t.id == active_thread_id),
            "archived thread {active_thread_id} still present in list_threads"
        );
        eprintln!("archive_thread OK: {active_thread_id} removed from listing");
    }

    #[tokio::test]
    #[ignore = "requires codex-acp and Codex login; exercises live approval Allow and Deny flows"]
    async fn live_codex_acp_approval_flow_test() {
        use t2code_harness::{ApprovalDecision, RunEvent, RunOutcome};

        let bin = std::env::var("CODEX_ACP_BIN").unwrap_or_else(|_| "codex-acp".to_owned());
        // `read-only` mode requires explicit user approval before editing files.
        let harness =
            CodexHarness::from_acp(AcpHarness::new(&bin).session_config("mode", "read-only"));
        let dir = tempfile::tempdir().unwrap();
        let note_path = dir.path().join("note.txt");
        std::fs::write(&note_path, "alpha\nbeta\ngamma\n").unwrap();

        let catalog = harness.list_models(dir.path()).await.unwrap();
        let settings = ModelSettings {
            model: Some(catalog.models[0].id.clone()),
            reasoning_effort: catalog.models[0]
                .reasoning_efforts
                .first()
                .map(|e| e.effort.clone()),
        };

        let created = harness
            .create_thread(dir.path(), &settings, PermissionMode::Auto)
            .await
            .unwrap();
        let mut active_id = created.id.clone();

        // First: Deny an apply_patch edit in read-only mode
        let mut handle_deny = harness.open_session(dir.path(), &active_id).await.unwrap();
        handle_deny
            .send_prompt(PromptInput {
                prompt: "Use apply_patch to edit `note.txt` and change `beta` to `DENIED_EDIT`. If permission is denied, stop and reply DENIED."
                    .to_owned(),
                images: Vec::new(),
                model_settings: settings.clone(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut saw_deny_prompt = false;
        let mut deny_outcome = None;
        while let Some(event) = handle_deny.next_event().await {
            match event {
                RunEvent::ThreadIdChanged(new_id) => active_id = new_id,
                RunEvent::ApprovalRequired(req) => {
                    eprintln!("  Approval (will Deny): {}", req.description);
                    saw_deny_prompt = true;
                    handle_deny
                        .respond(req.id, ApprovalDecision::Deny)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(outcome) => {
                    deny_outcome = Some(outcome);
                    break;
                }
                _ => {}
            }
        }
        handle_deny.close().await;
        let after_deny_contents = std::fs::read_to_string(&note_path).unwrap();
        eprintln!("Approval Deny phase done: saw={saw_deny_prompt} outcome={deny_outcome:?}");

        // Second: Allow an apply_patch edit in read-only mode
        let mut handle_allow = harness.open_session(dir.path(), &active_id).await.unwrap();
        handle_allow
            .send_prompt(PromptInput {
                prompt: "Use apply_patch to edit `note.txt` and change `beta` to `ALLOWED_EDIT`. Then reply ALLOWED."
                    .to_owned(),
                images: Vec::new(),
                model_settings: settings.clone(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut saw_allow_prompt = false;
        let mut allow_outcome = None;
        while let Some(event) = handle_allow.next_event().await {
            match event {
                RunEvent::ThreadIdChanged(new_id) => active_id = new_id,
                RunEvent::ApprovalRequired(req) => {
                    eprintln!("  Approval (will Allow): {}", req.description);
                    saw_allow_prompt = true;
                    handle_allow
                        .respond(req.id, ApprovalDecision::Allow)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(outcome) => {
                    allow_outcome = Some(outcome);
                    break;
                }
                _ => {}
            }
        }
        handle_allow.close().await;
        let after_allow_contents = std::fs::read_to_string(&note_path).unwrap();

        // Archive the temporary session before asserting so it does not clutter Codex history.
        let archive_result = harness.archive_thread(dir.path(), &active_id).await;
        eprintln!("Approval test cleanup: {active_id} -> {archive_result:?}");
        archive_result.unwrap();

        assert!(saw_deny_prompt, "expected ApprovalRequired for Deny test");
        assert!(
            matches!(
                deny_outcome,
                Some(RunOutcome::Cancelled | RunOutcome::Succeeded)
            ),
            "expected Cancelled or Succeeded after Deny, got {deny_outcome:?}"
        );
        assert_eq!(
            after_deny_contents, "alpha\nbeta\ngamma\n",
            "denied edit should not have modified note.txt"
        );
        assert!(saw_allow_prompt, "expected ApprovalRequired for Allow test");
        assert_eq!(allow_outcome, Some(RunOutcome::Succeeded));
        assert_eq!(
            after_allow_contents, "alpha\nALLOWED_EDIT\ngamma\n",
            "allowed edit should have modified note.txt"
        );
        eprintln!("Approval Allow & Deny OK");
    }
}
