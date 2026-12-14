//! Mistral Vibe harness implemented as a thin wrapper over `t2code-harness-acp`.

use t2code_harness::{CompactContext, PromptInput, SessionHandle};

t2code_harness_acp::define_acp_harness! {
    /// Mistral Vibe exposed through its Agent Client Protocol (ACP) adapter (`vibe-acp`).
    pub struct MistralVibeHarness {
        id: "mistral-vibe",
        display_name: "Mistral Vibe",
        default_command: "vibe-acp",
        default_args: [],
        compact_action: compact_mistral_vibe,
    }
}

async fn compact_mistral_vibe(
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
    fn defaults_to_vibe_acp_with_mistral_vibe_identity() {
        let harness = MistralVibeHarness::default();
        assert_eq!(harness.id(), "mistral-vibe");
        assert_eq!(harness.display_name(), "Mistral Vibe");
        assert_eq!(harness.acp().config().command(), Path::new("vibe-acp"));
        assert!(harness.acp().config().arguments().is_empty());
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = MistralVibeHarness::with_command("/usr/local/bin/vibe-acp", ["--verbose"]);
        assert_eq!(harness.id(), "mistral-vibe");
        assert_eq!(harness.display_name(), "Mistral Vibe");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/vibe-acp")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_mistral_vibe_identity() {
        let harness = MistralVibeHarness::from_acp(
            AcpHarness::new("/custom/vibe-acp")
                .arg("--verbose")
                .env("MISTRAL_API_KEY", "test-key"),
        );
        assert_eq!(harness.id(), "mistral-vibe");
        assert_eq!(harness.display_name(), "Mistral Vibe");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/custom/vibe-acp")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("MISTRAL_API_KEY")
                .map(String::as_str),
            Some("test-key")
        );
    }
}
