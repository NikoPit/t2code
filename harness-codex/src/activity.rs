use std::path::Path;

use codex_codes::{
    CommandExecutionStatus as CodexCommandStatus, FileUpdateChange,
    McpToolCallStatus as CodexMcpStatus, PatchApplyStatus, PatchChangeKind,
};

use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, FileChange, FileChangeKind,
    TranscriptMessageId,
};

/// Extracts the script from Codex's POSIX shell wrapper for display only.
pub(super) fn display_command(command: &str) -> Option<String> {
    // Decode the serialized arguments so quoting inside the script stays intact.
    let args = shlex::split(command)?;
    let [shell, flag, script] = args.as_slice() else {
        return None;
    };
    let shell = Path::new(shell).file_name()?.to_str()?;
    if matches!(shell, "zsh" | "bash" | "sh") && matches!(flag.as_str(), "-lc" | "-c") {
        Some(script.clone())
    } else {
        // Unrecognized commands keep their original display text.
        None
    }
}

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

pub(super) fn file_change_activities(
    item_id: &TranscriptMessageId,
    changes: Vec<FileUpdateChange>,
    status: PatchApplyStatus,
) -> Vec<(TranscriptMessageId, AgentActivity)> {
    let status = Some(file_change_status(status));
    changes
        .into_iter()
        .map(|change| {
            // Use the source path so IDs match across live updates and saved history,
            // even when Codex reports the files in a different order.
            let id = format!("{}:file:{}", item_id.as_str(), change.path).into();
            let change = FileChange {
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
            };
            (
                id,
                AgentActivity {
                    status,
                    kind: AgentActivityKind::FileChange { change },
                },
            )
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

#[cfg(test)]
mod tests {
    use super::display_command;

    #[test]
    fn unwraps_codex_posix_shells_with_optional_absolute_paths() {
        for shell in [
            "zsh",
            "/bin/zsh",
            "/nix/store/example-zsh/bin/zsh",
            "bash",
            "/bin/bash",
            "sh",
            "/bin/sh",
        ] {
            for flag in ["-lc", "-c"] {
                let command = format!("{shell} {flag} 'cargo test --all'");
                assert_eq!(
                    display_command(&command).as_deref(),
                    Some("cargo test --all"),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn decodes_outer_quoting_without_changing_script_quotes() {
        let command = r#"/bin/zsh -lc 'printf '"'"'%s\n'"'"' "$HOME" && echo "你好"'"#;
        assert_eq!(
            display_command(command).as_deref(),
            Some(r#"printf '%s\n' "$HOME" && echo "你好""#)
        );
    }

    #[test]
    fn preserves_multiline_scripts_and_unwraps_only_the_outer_shell() {
        let command = "/bin/zsh -lc 'bash -c \"echo nested\"\necho done'";
        assert_eq!(
            display_command(command).as_deref(),
            Some("bash -c \"echo nested\"\necho done")
        );
    }

    #[test]
    fn keeps_original_display_for_unrecognized_or_malformed_invocations() {
        for command in [
            "",
            "cargo test --all",
            "/bin/zsh -lc 'unterminated",
            "/bin/zsh -lc",
            "/bin/zsh -l 'cargo test'",
            "/bin/fish -c 'cargo test'",
            "/bin/zsh -lc 'echo \"$1\"' value",
            "/bin/zsh -lc 'echo hello' && echo done",
            "env /bin/zsh -lc 'cargo test'",
        ] {
            assert_eq!(display_command(command), None, "{command}");
        }
    }
}
