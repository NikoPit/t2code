use codex_codes::{Notification, ServerRequest};

use t2code_harness::{
    AgentStatus, AssistantContentBlock, ImageSource, RunEvent, ThreadMessageContent,
};

use super::{
    activity::display_command,
    items::{assistant_blocks, generated_image_source, normalize_item as normalize_thread_item},
};

#[derive(Clone, Copy)]
pub(super) enum ApprovalKind {
    Command,
    FileChange,
}

#[derive(Default)]
pub(super) struct CodexEventNormalizer {
    pending_images: Option<PendingAssistantImages>,
}

struct PendingAssistantImages {
    item_id: String,
    text: String,
    sources: Vec<ImageSource>,
}

impl CodexEventNormalizer {
    pub(super) fn normalize_notification(&mut self, notification: Notification) -> Vec<RunEvent> {
        match notification {
            Notification::TurnStarted(_) => vec![RunEvent::Status(AgentStatus::Working)],
            Notification::AgentMessageDelta(delta) => vec![RunEvent::AssistantTextDelta {
                item_id: delta.item_id,
                delta: delta.delta,
            }],
            Notification::ItemStarted(event) => self.normalize_item(event.item, false),
            Notification::ItemCompleted(event) => self.normalize_item(event.item, true),
            Notification::Error(error) if error.will_retry => {
                vec![RunEvent::Status(AgentStatus::Custom {
                    text: error.error.message,
                    show_spinner: true,
                })]
            }
            Notification::Error(error) => vec![RunEvent::Diagnostic(error.error.message)],
            _ => Vec::new(),
        }
    }

    fn normalize_item(&mut self, item: codex_codes::ThreadItem, completed: bool) -> Vec<RunEvent> {
        let is_image = matches!(
            item.payload,
            codex_codes::ThreadItemPayload::ImageGeneration { .. }
                | codex_codes::ThreadItemPayload::ImageView { .. }
        );
        if !is_image {
            self.pending_images = None;
        }
        if !completed && is_image {
            return Vec::new();
        }
        if completed {
            match &item.payload {
                codex_codes::ThreadItemPayload::ImageGeneration {
                    image, saved_path, ..
                } => {
                    let source = generated_image_source(image, saved_path.as_ref());
                    if let Some(pending) = self.pending_images.as_mut().filter(|pending| {
                        pending.sources.len() < super::items::markdown_image_count(&pending.text)
                    }) {
                        pending.sources.push(source);
                        return vec![RunEvent::AssistantContent {
                            item_id: pending.item_id.clone(),
                            blocks: assistant_blocks(&pending.text, &pending.sources),
                        }];
                    }
                }
                codex_codes::ThreadItemPayload::ImageView { path, .. } => {
                    let source = ImageSource::Path(path.0.clone());
                    if let Some(pending) = self.pending_images.as_mut().filter(|pending| {
                        pending.sources.len() < super::items::markdown_image_count(&pending.text)
                    }) {
                        pending.sources.push(source);
                        return vec![RunEvent::AssistantContent {
                            item_id: pending.item_id.clone(),
                            blocks: assistant_blocks(&pending.text, &pending.sources),
                        }];
                    }
                }
                _ => {}
            }
        }

        normalize_thread_item(item)
            .into_iter()
            .filter_map(|message| match message.content {
                ThreadMessageContent::Assistant { blocks } if completed => {
                    let text = blocks
                        .iter()
                        .filter_map(|block| match block {
                            AssistantContentBlock::Markdown(text) => Some(text.as_str()),
                            AssistantContentBlock::Image { .. } => None,
                        })
                        .collect::<String>();
                    if super::items::markdown_image_count(&text) > 0 {
                        self.pending_images = Some(PendingAssistantImages {
                            item_id: message.id.clone(),
                            text,
                            sources: Vec::new(),
                        });
                    }
                    Some(RunEvent::AssistantMessage {
                        item_id: message.id,
                        blocks,
                    })
                }
                ThreadMessageContent::Activity(activity) => Some(RunEvent::Activity {
                    item_id: message.id,
                    activity,
                }),
                ThreadMessageContent::User { .. } | ThreadMessageContent::Assistant { .. } => None,
            })
            .collect::<Vec<_>>()
    }
}

#[cfg(test)]
pub(super) fn normalize_notification(notification: Notification) -> Vec<RunEvent> {
    CodexEventNormalizer::default().normalize_notification(notification)
}

#[cfg(test)]
pub(super) fn normalize_run_notification(
    notification: Notification,
    reconnecting: &mut bool,
) -> Vec<RunEvent> {
    normalize_run_notification_with_state(
        notification,
        reconnecting,
        &mut CodexEventNormalizer::default(),
    )
}

pub(super) fn normalize_run_notification_with_state(
    notification: Notification,
    reconnecting: &mut bool,
    normalizer: &mut CodexEventNormalizer,
) -> Vec<RunEvent> {
    let retrying = matches!(&notification, Notification::Error(error) if error.will_retry);
    let mut events = normalizer.normalize_notification(notification);
    if retrying {
        *reconnecting = true;
    } else if std::mem::replace(reconnecting, false) {
        events.insert(0, RunEvent::Status(AgentStatus::Working));
    }
    events
}

pub(super) fn belongs_to_turn(notification: &Notification, turn_id: &str) -> bool {
    let notification_turn_id = match notification {
        Notification::TurnStarted(event) => Some(event.turn.id.as_str()),
        Notification::AgentMessageDelta(event) => Some(event.turn_id.as_str()),
        Notification::ItemStarted(event) => Some(event.turn_id.as_str()),
        Notification::ItemCompleted(event) => Some(event.turn_id.as_str()),
        _ => None,
    };
    notification_turn_id.is_none_or(|notification_turn_id| notification_turn_id == turn_id)
}

pub(super) fn normalize_approval(request: &ServerRequest) -> Option<(ApprovalKind, String)> {
    let (kind, action, reason, root) = match request {
        ServerRequest::CmdExecApproval(params) => (
            ApprovalKind::Command,
            params
                .command
                .as_deref()
                .map(|command| {
                    let display = display_command(command);
                    format!("$ {}", display.as_deref().unwrap_or(command))
                })
                .unwrap_or_else(|| "Run the displayed command".to_owned()),
            params.reason.as_deref(),
            None,
        ),
        ServerRequest::FileChangeApproval(params) => (
            ApprovalKind::FileChange,
            "Apply the displayed file changes".to_owned(),
            params.reason.as_deref(),
            params.grant_root.as_deref(),
        ),
        _ => return None,
    };
    let mut description = action;
    if let Some(reason) = reason {
        description.push_str("\n\n");
        description.push_str(reason);
    }
    if let Some(root) = root {
        description.push_str(&format!("\nRequested write access: {root}"));
    }
    Some((kind, description))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_codes::{
        CommandExecutionStatus, PatchApplyStatus, PatchChangeKind, ThreadItem, ThreadItemPayload,
    };
    use serde_json::json;
    use t2code_harness::{
        ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind, ImageSource,
    };

    fn notification(method: &str, params: serde_json::Value) -> Notification {
        Notification::from_envelope(method, Some(params)).unwrap()
    }

    fn normalize_item(item: codex_codes::ThreadItem, completed: bool) -> Vec<RunEvent> {
        CodexEventNormalizer::default().normalize_item(item, completed)
    }

    #[test]
    fn normalizes_incremental_and_final_assistant_text_separately() {
        let delta = normalize_notification(notification(
            "item/agentMessage/delta",
            json!({"itemId": "1", "delta": "hello"}),
        ))
        .pop();
        assert!(
            matches!(delta, Some(RunEvent::AssistantTextDelta { item_id, delta })
            if item_id == "1" && delta == "hello")
        );

        let message = normalize_notification(notification(
            "item/completed",
            json!({"item": {"id": "1", "type": "agentMessage", "text": "hello!"}}),
        ))
        .pop();
        assert!(
            matches!(message, Some(RunEvent::AssistantMessage { item_id, blocks })
            if item_id == "1"
                && blocks == [AssistantContentBlock::Markdown("hello!".to_owned())])
        );
    }

    #[test]
    fn preserves_generated_image_data_and_saved_path() {
        let event = normalize_notification(notification(
            "item/completed",
            json!({
                "item": {
                    "id": "image-1",
                    "type": "imageGeneration",
                    "status": "completed",
                    "result": "aGVsbG8=",
                    "savedPath": "/tmp/generated.png"
                }
            }),
        ))
        .pop();

        assert!(matches!(
            event,
            Some(RunEvent::Activity {
                item_id,
                activity: AgentActivity {
                    kind: AgentActivityKind::Image { source },
                    ..
                }
            }) if item_id == "image-1"
                && source == ImageSource::Path("/tmp/generated.png".to_owned())
        ));
    }

    #[test]
    fn preserves_inline_generated_image_data_when_no_saved_path_exists() {
        let event = normalize_notification(notification(
            "item/completed",
            json!({
                "item": {
                    "id": "image-2",
                    "type": "imageGeneration",
                    "status": "completed",
                    "result": "data:image/png;base64,aGVsbG8="
                }
            }),
        ))
        .pop();

        assert!(matches!(
            event,
            Some(RunEvent::Activity {
                item_id,
                activity: AgentActivity {
                    kind: AgentActivityKind::Image { source },
                    ..
                }
            }) if item_id == "image-2"
                && source == ImageSource::Base64("aGVsbG8=".to_owned())
        ));
    }

    #[test]
    fn live_image_items_update_their_assistant_content_in_the_adapter() {
        let mut normalizer = CodexEventNormalizer::default();
        let assistant = serde_json::from_value::<codex_codes::ThreadItem>(json!({
            "id": "assistant-1",
            "type": "agentMessage",
            "text": "Before ![chart](chart.png) after."
        }))
        .unwrap();
        let initial = normalizer
            .normalize_notification(notification("item/completed", json!({"item": assistant})));
        assert!(matches!(
            initial.as_slice(),
            [RunEvent::AssistantMessage { item_id, blocks }]
                if item_id == "assistant-1"
                    && blocks.as_slice() == [AssistantContentBlock::Markdown(
                        "Before ![chart](chart.png) after.".to_owned()
                    )]
        ));

        let image = serde_json::from_value::<codex_codes::ThreadItem>(json!({
            "id": "image-1",
            "type": "imageGeneration",
            "status": "completed",
            "result": "aGVsbG8="
        }))
        .unwrap();
        let update = normalizer
            .normalize_notification(notification("item/completed", json!({"item": image})));
        assert!(matches!(
            update.as_slice(),
            [RunEvent::AssistantContent { item_id, blocks }]
                if item_id == "assistant-1"
                    && blocks.as_slice() == [
                        AssistantContentBlock::Markdown("Before ".to_owned()),
                        AssistantContentBlock::Image {
                            source: ImageSource::Base64("aGVsbG8=".to_owned()),
                            alt_text: "chart".to_owned(),
                        },
                        AssistantContentBlock::Markdown(" after.".to_owned()),
                    ]
        ));
    }

    #[test]
    fn retryable_codex_errors_are_in_progress_statuses() {
        let event = normalize_notification(notification(
            "error",
            json!({
                "error": {"message": "Reconnecting 1/5"},
                "threadId": "thread",
                "turnId": "turn",
                "willRetry": true
            }),
        ))
        .pop();

        assert!(matches!(
            event,
            Some(RunEvent::Status(AgentStatus::Custom {
                text,
                show_spinner: true
            })) if text == "Reconnecting 1/5"
        ));

        let event = normalize_notification(notification(
            "error",
            json!({
                "error": {"message": "Request failed"},
                "threadId": "thread",
                "turnId": "turn",
                "willRetry": false
            }),
        ))
        .pop();
        assert!(matches!(
            event,
            Some(RunEvent::Diagnostic(message)) if message == "Request failed"
        ));
    }

    #[test]
    fn recovered_run_status_clears_on_the_next_codex_notification() {
        let mut reconnecting = false;
        let retry = notification(
            "error",
            json!({
                "error": {"message": "Reconnecting 1/5"},
                "threadId": "thread",
                "turnId": "turn",
                "willRetry": true
            }),
        );
        assert!(matches!(
            normalize_run_notification(retry, &mut reconnecting).as_slice(),
            [RunEvent::Status(AgentStatus::Custom { text, show_spinner: true })]
                if text == "Reconnecting 1/5"
        ));

        let resumed = notification(
            "item/agentMessage/delta",
            json!({"itemId": "item", "turnId": "turn", "delta": "hello"}),
        );
        assert!(matches!(
            normalize_run_notification(resumed, &mut reconnecting).as_slice(),
            [
                RunEvent::Status(AgentStatus::Working),
                RunEvent::AssistantTextDelta { .. }
            ]
        ));
        assert!(!reconnecting);
    }

    #[test]
    fn preserves_the_command_and_reason_for_human_approval() {
        let request = ServerRequest::from_envelope(
            "item/commandExecution/requestApproval",
            Some(json!({
                "command": "cargo test", "reason": "Needs network access"
            })),
        )
        .unwrap();
        let (kind, description) = normalize_approval(&request).unwrap();
        assert!(matches!(kind, ApprovalKind::Command));
        assert_eq!(description, "$ cargo test\n\nNeeds network access");
    }

    #[test]
    fn approval_commands_use_the_activity_display_without_changing_script_text() {
        for (command, expected) in [
            ("/bin/zsh -lc 'cargo test --all'", "$ cargo test --all"),
            (
                r#"/bin/zsh -lc 'printf "%s\n" "$HOME"
echo done'"#,
                r#"$ printf "%s\n" "$HOME"
echo done"#,
            ),
            ("/bin/fish -c 'cargo test'", "$ /bin/fish -c 'cargo test'"),
            ("/bin/zsh -lc 'unterminated", "$ /bin/zsh -lc 'unterminated"),
        ] {
            let request = ServerRequest::from_envelope(
                "item/commandExecution/requestApproval",
                Some(json!({ "command": command })),
            )
            .unwrap();
            let (_, description) = normalize_approval(&request).unwrap();
            assert_eq!(description, expected, "{command}");
        }
    }

    #[test]
    fn file_approvals_and_missing_commands_do_not_get_a_shell_prompt() {
        let request = ServerRequest::from_envelope(
            "item/fileChange/requestApproval",
            Some(json!({
                "reason": "Update the configuration",
                "grantRoot": "/tmp/t2code-tests"
            })),
        )
        .unwrap();
        let (kind, description) = normalize_approval(&request).unwrap();
        assert!(matches!(kind, ApprovalKind::FileChange));
        assert_eq!(
            description,
            "Apply the displayed file changes\n\nUpdate the configuration\nRequested write access: /tmp/t2code-tests"
        );

        let request =
            ServerRequest::from_envelope("item/commandExecution/requestApproval", Some(json!({})))
                .unwrap();
        let (_, description) = normalize_approval(&request).unwrap();
        assert_eq!(description, "Run the displayed command");
    }

    #[test]
    fn normalizes_command_execution_as_its_own_activity() {
        let event = normalize_item(
            ThreadItem::from(ThreadItemPayload::CommandExecution {
                aggregated_output: Some("first\nsecond".to_owned()),
                command: "cargo test --all".to_owned(),
                command_actions: Vec::new(),
                cwd: serde_json::Value::Null,
                duration_ms: None,
                exit_code: Some(0),
                id: "tool-1".to_owned(),
                plugin_id: None,
                process_id: None,
                script_path: None,
                source: None,
                status: CommandExecutionStatus::Completed,
            }),
            true,
        )
        .pop()
        .unwrap();

        assert!(matches!(
            event,
            RunEvent::Activity {
                activity: AgentActivity {
                    status: Some(ActivityStatus::Completed),
                    kind: AgentActivityKind::CommandExecution {
                        command,
                        display_command: None,
                        output: Some(output),
                        exit_code: Some(0),
                    },
                },
                ..
            } if command == "cargo test --all" && output == "first\nsecond"
        ));
    }

    #[test]
    fn preserves_original_commands_and_derives_display_for_live_events() {
        let command = "/bin/zsh -lc 'cargo test --all'";
        for (method, status) in [
            ("item/started", "inProgress"),
            ("item/completed", "completed"),
        ] {
            let event = normalize_notification(notification(
                method,
                json!({"item": {
                    "id": "tool-1",
                    "type": "commandExecution",
                    "command": command,
                    "commandActions": [],
                    "cwd": null,
                    "status": status
                }}),
            ))
            .pop()
            .unwrap();

            assert!(matches!(
                event,
                RunEvent::Activity {
                    activity: AgentActivity {
                        kind: AgentActivityKind::CommandExecution {
                            command: original,
                            display_command: Some(display),
                            ..
                        },
                        ..
                    },
                    ..
                } if original == command && display == "cargo test --all"
            ));
        }
    }

    #[test]
    fn preserves_file_changes_as_structured_edits() {
        let event = normalize_item(
            ThreadItem::from(ThreadItemPayload::FileChange {
                changes: vec![codex_codes::FileUpdateChange {
                    path: "src/main.rs".to_owned(),
                    kind: PatchChangeKind::Update { move_path: None },
                    diff: "@@ -1 +1 @@\n-old\n+new".to_owned(),
                }],
                id: "file-change-1".to_owned(),
                status: PatchApplyStatus::Completed,
            }),
            true,
        )
        .pop()
        .unwrap();

        assert!(matches!(
            event,
            RunEvent::Activity {
                activity: AgentActivity {
                    status: Some(ActivityStatus::Completed),
                    kind: AgentActivityKind::FileChange { change },
                },
                ..
            } if change == FileChange {
                path: "src/main.rs".to_owned(),
                kind: FileChangeKind::Modified,
                diff: "@@ -1 +1 @@\n-old\n+new".to_owned(),
            }
        ));
    }

    #[test]
    fn splits_file_changes_in_order_and_preserves_each_status() {
        for (method, status, expected_status) in [
            ("item/started", "inProgress", ActivityStatus::Running),
            ("item/completed", "completed", ActivityStatus::Completed),
            ("item/completed", "failed", ActivityStatus::Failed),
            ("item/completed", "declined", ActivityStatus::Denied),
        ] {
            let events = normalize_notification(notification(
                method,
                json!({"item": {
                    "id": "patch-1",
                    "type": "fileChange",
                    "status": status,
                    "changes": [
                        {"path": "src/main.rs", "kind": {"type": "update", "move_path": null},
                         "diff": "-old\n+new"},
                        {"path": "src/lib.rs", "kind": {"type": "add"}, "diff": "+library"}
                    ]
                }}),
            ));
            let activities = events
                .into_iter()
                .map(|event| match event {
                    RunEvent::Activity { item_id, activity } => (item_id, activity),
                    other => panic!("unexpected event: {other:?}"),
                })
                .collect::<Vec<_>>();

            assert_eq!(
                activities,
                vec![
                    (
                        "patch-1:file:src/main.rs".to_owned(),
                        AgentActivity {
                            status: Some(expected_status),
                            kind: AgentActivityKind::FileChange {
                                change: FileChange {
                                    path: "src/main.rs".to_owned(),
                                    kind: FileChangeKind::Modified,
                                    diff: "-old\n+new".to_owned(),
                                },
                            },
                        },
                    ),
                    (
                        "patch-1:file:src/lib.rs".to_owned(),
                        AgentActivity {
                            status: Some(expected_status),
                            kind: AgentActivityKind::FileChange {
                                change: FileChange {
                                    path: "src/lib.rs".to_owned(),
                                    kind: FileChangeKind::Added,
                                    diff: "+library".to_owned(),
                                },
                            },
                        },
                    ),
                ]
            );
        }
    }

    #[test]
    fn omits_empty_file_change_batches() {
        assert!(
            normalize_item(
                ThreadItem::from(ThreadItemPayload::FileChange {
                    id: "empty-patch".to_owned(),
                    changes: Vec::new(),
                    status: PatchApplyStatus::Completed,
                }),
                true,
            )
            .is_empty()
        );
    }

    #[test]
    fn normalizes_mcp_as_a_separate_activity_kind() {
        let item = serde_json::from_value::<ThreadItem>(json!({
            "id": "mcp-1",
            "type": "mcpToolCall",
            "server": "docs",
            "tool": "search",
            "arguments": {"query": "rust enum"},
            "status": "completed",
            "result": {"content": [], "structuredContent": {}}
        }))
        .unwrap();

        assert!(matches!(
            normalize_item(item, true).pop(),
            Some(RunEvent::Activity {
                activity: AgentActivity {
                    kind: AgentActivityKind::McpCall {
                        server,
                        tool,
                        input,
                        ..
                    },
                    ..
                },
                ..
            }) if server == "docs"
                && tool == "search"
                && input == json!({"query": "rust enum"})
        ));
    }
}
