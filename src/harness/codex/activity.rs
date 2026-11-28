use codex_codes::{
    CommandExecutionStatus as CodexCommandStatus, FileUpdateChange,
    McpToolCallStatus as CodexMcpStatus, PatchApplyStatus, PatchChangeKind,
};

use crate::harness::{ActivityStatus, FileChange, FileChangeKind};

pub(super) fn command_status(status: CodexCommandStatus) -> ActivityStatus {
    match status {
        CodexCommandStatus::InProgress => ActivityStatus::Running,
        CodexCommandStatus::Completed => ActivityStatus::Completed,
        CodexCommandStatus::Failed => ActivityStatus::Failed,
        CodexCommandStatus::Declined => ActivityStatus::Denied,
    }
}

pub(super) fn file_change_status(status: PatchApplyStatus) -> ActivityStatus {
    match status {
        PatchApplyStatus::InProgress => ActivityStatus::Running,
        PatchApplyStatus::Completed => ActivityStatus::Completed,
        PatchApplyStatus::Failed => ActivityStatus::Failed,
        PatchApplyStatus::Declined => ActivityStatus::Denied,
    }
}

pub(super) fn mcp_status(status: CodexMcpStatus) -> ActivityStatus {
    match status {
        CodexMcpStatus::InProgress => ActivityStatus::Running,
        CodexMcpStatus::Completed => ActivityStatus::Completed,
        CodexMcpStatus::Failed => ActivityStatus::Failed,
    }
}

pub(super) fn file_changes(changes: Vec<FileUpdateChange>) -> Vec<FileChange> {
    changes
        .into_iter()
        .map(|change| FileChange {
            path: change.path,
            kind: match change.kind {
                PatchChangeKind::Add => FileChangeKind::Added,
                PatchChangeKind::Delete => FileChangeKind::Deleted,
                PatchChangeKind::Update {
                    move_path: Some(to),
                } => FileChangeKind::Renamed { to },
                PatchChangeKind::Update { move_path: None } => FileChangeKind::Modified,
            },
            diff: change.diff,
        })
        .collect()
}

pub(super) fn mcp_output(content: Vec<serde_json::Value>) -> String {
    content
        .into_iter()
        .map(|item| {
            item.get("text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| item.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}
