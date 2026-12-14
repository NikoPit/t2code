//! Claude Code harness implemented as a thin wrapper over `t2code-harness-acp`.

use t2code_harness::{CompactContext, PromptInput, SessionHandle};

t2code_harness_acp::define_acp_harness! {
    /// Claude Code exposed through its Agent Client Protocol (ACP) adapter (`claude-agent-acp`).
    pub struct ClaudeCodeHarness {
        id: "claude-code",
        display_name: "Claude Code",
        default_command: "claude-agent-acp",
        default_args: [],
        compact_action: compact_claude_code,
    }
}

async fn compact_claude_code(
    session: &SessionHandle,
    context: CompactContext<'_>,
) -> anyhow::Result<()> {
    session
        .send_prompt(PromptInput {
            prompt: "/compact".to_owned(),
            images: Vec::new(),
            model_settings: context.model_settings.clone(),
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use t2code_harness::Harness;
    use t2code_harness_acp::AcpHarness;

    use super::*;

    #[test]
    fn defaults_to_claude_agent_acp_with_claude_code_identity() {
        let harness = ClaudeCodeHarness::default();
        assert_eq!(harness.id(), "claude-code");
        assert_eq!(harness.display_name(), "Claude Code");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("claude-agent-acp")
        );
        assert!(harness.acp().config().arguments().is_empty());
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness =
            ClaudeCodeHarness::with_command("/usr/local/bin/claude-agent-acp", ["--verbose"]);
        assert_eq!(harness.id(), "claude-code");
        assert_eq!(harness.display_name(), "Claude Code");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/claude-agent-acp")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_claude_code_identity() {
        let harness = ClaudeCodeHarness::from_acp(
            AcpHarness::new("/custom/claude-agent-acp")
                .arg("--verbose")
                .env("ANTHROPIC_API_KEY", "test-key"),
        );
        assert_eq!(harness.id(), "claude-code");
        assert_eq!(harness.display_name(), "Claude Code");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/custom/claude-agent-acp")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("ANTHROPIC_API_KEY")
                .map(String::as_str),
            Some("test-key")
        );
    }
}
