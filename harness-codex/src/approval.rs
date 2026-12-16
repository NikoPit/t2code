//! Approval requests the app server sends, and the decisions that answer them.

use serde_json::{Value, json};
use t2code_harness::ApprovalDecision;

use crate::{
    activity::display_command,
    schema::{
        CommandExecutionApprovalParams, FileChangeApprovalParams, PermissionsApprovalParams,
        ThreadItem,
    },
};

/// Which server-side approval a pending request answers.
///
/// The three approval methods have three different decision shapes, so the kind decides how a
/// binary allow/deny becomes a response.
#[derive(Debug, Clone)]
pub(crate) enum PendingApproval {
    /// `item/commandExecution/requestApproval`: `accept` or `decline`.
    Command,
    /// `item/fileChange/requestApproval`: `accept` or `decline`.
    FileChange,
    /// `item/permissions/requestApproval`: the grants to allow, or an empty grant to deny.
    Permissions { permissions: Value },
}

/// Human-readable prompt for a command approval, mirroring the command activities it approves.
pub(crate) fn command_description(params: &CommandExecutionApprovalParams) -> String {
    let mut description = match params
        .command
        .as_deref()
        .filter(|command| !command.trim().is_empty())
    {
        Some(command) => format!(
            "$ {}",
            display_command(command).as_deref().unwrap_or(command)
        ),
        None => match params.kind.as_deref() {
            Some("writeStdin") => "Send input to the running command".to_owned(),
            _ => "Run the displayed command".to_owned(),
        },
    };
    if let Some(reason) = params
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        description.push_str("\n\n");
        description.push_str(reason);
    }
    description
}

/// Human-readable prompt for a file-change approval.
///
/// The request itself carries no paths, so they come from the `fileChange` item it refers to.
pub(crate) fn file_change_description(
    params: &FileChangeApprovalParams,
    item: Option<&ThreadItem>,
) -> String {
    let mut description = params
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("Apply file changes")
        .to_owned();

    let mut paths = Vec::new();
    if let Some(ThreadItem::FileChange(change)) = item {
        for update in &change.changes {
            if !paths.contains(&update.path) && !description.contains(&update.path) {
                paths.push(update.path.clone());
            }
        }
    }
    if paths.is_empty()
        && let Some(root) = params
            .grant_root
            .as_deref()
            .filter(|root| !root.trim().is_empty())
    {
        paths.push(root.to_owned());
    }
    if !paths.is_empty() {
        description.push_str("\n\n");
        description.push_str(&paths.join("\n"));
    }
    description
}

/// Human-readable prompt for a permission-profile approval.
pub(crate) fn permissions_description(params: &PermissionsApprovalParams) -> String {
    let mut description = params
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("Grant additional permissions")
        .to_owned();
    if let Some(cwd) = params.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()) {
        description.push_str("\n\n");
        description.push_str(cwd);
    }
    description
}

/// Turns a binary decision into the shape the server request expects.
///
/// `ApprovalDecision` has no "for this session" answer, so an allow is always a one-off `accept`
/// and a deny is always `decline`.
pub(crate) fn reply(kind: &PendingApproval, decision: ApprovalDecision) -> Value {
    match kind {
        PendingApproval::Command | PendingApproval::FileChange => {
            let decision = match decision {
                ApprovalDecision::Allow => "accept",
                ApprovalDecision::Deny => "decline",
            };
            json!({ "decision": decision })
        }
        PendingApproval::Permissions { permissions } => {
            let granted = match decision {
                ApprovalDecision::Allow => permissions.clone(),
                ApprovalDecision::Deny => json!({}),
            };
            json!({ "permissions": granted, "scope": "turn" })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_shell_wrapped_commands_without_the_wrapper() {
        let params: CommandExecutionApprovalParams = serde_json::from_value(json!({
            "threadId": "t",
            "turnId": "turn",
            "itemId": "exec-1",
            "startedAtMs": 1,
            "kind": "command",
            "command": "/run/current-system/sw/bin/zsh -lc 'rm -rf build'",
            "reason": "needs write access",
        }))
        .expect("params parse");
        assert_eq!(
            command_description(&params),
            "$ rm -rf build\n\nneeds write access"
        );
    }

    #[test]
    fn describes_stdin_approvals_without_a_command() {
        let params: CommandExecutionApprovalParams = serde_json::from_value(json!({
            "threadId": "t",
            "turnId": "turn",
            "itemId": "exec-1",
            "startedAtMs": 1,
            "kind": "writeStdin",
        }))
        .expect("params parse");
        assert_eq!(
            command_description(&params),
            "Send input to the running command"
        );
    }

    #[test]
    fn lists_the_paths_of_the_file_change_item_it_approves() {
        let params: FileChangeApprovalParams = serde_json::from_value(json!({
            "threadId": "t",
            "turnId": "turn",
            "itemId": "exec-2",
            "startedAtMs": 1,
        }))
        .expect("params parse");
        let item = ThreadItem::parse(&json!({
            "type": "fileChange",
            "id": "exec-2",
            "status": "inProgress",
            "changes": [
                {"path": "src/lib.rs", "kind": {"type": "update", "move_path": null}, "diff": ""},
                {"path": "src/main.rs", "kind": {"type": "update", "move_path": null}, "diff": ""},
            ],
        }));
        assert_eq!(
            file_change_description(&params, item.as_ref()),
            "Apply file changes\n\nsrc/lib.rs\nsrc/main.rs"
        );
        assert_eq!(file_change_description(&params, None), "Apply file changes");
    }

    #[test]
    fn answers_each_approval_method_with_its_own_decision_shape() {
        assert_eq!(
            reply(&PendingApproval::Command, ApprovalDecision::Allow),
            json!({"decision": "accept"})
        );
        assert_eq!(
            reply(&PendingApproval::FileChange, ApprovalDecision::Deny),
            json!({"decision": "decline"})
        );
        assert_eq!(
            reply(
                &PendingApproval::Permissions {
                    permissions: json!({"network": {"enabled": true}, "fileSystem": null}),
                },
                ApprovalDecision::Allow,
            ),
            json!({
                "permissions": {"network": {"enabled": true}, "fileSystem": null},
                "scope": "turn",
            })
        );
        assert_eq!(
            reply(
                &PendingApproval::Permissions {
                    permissions: json!({"network": {"enabled": true}}),
                },
                ApprovalDecision::Deny,
            ),
            json!({"permissions": {}, "scope": "turn"})
        );
    }
}
