//! Hermes Agent harness implemented as a thin wrapper over `t2code-harness-acp`.

use t2code_harness::{CompactContext, PromptInput, SessionHandle};

t2code_harness_acp::define_acp_harness! {
    /// Hermes Agent exposed through its Agent Client Protocol (ACP) adapter (`hermes acp`).
    pub struct HermesHarness {
        id: "hermes",
        display_name: "Hermes",
        default_command: "hermes",
        default_args: ["acp"],
        compact_action: compact_hermes,
    }
}

async fn compact_hermes(
    session: &SessionHandle,
    context: CompactContext<'_>,
) -> anyhow::Result<()> {
    session
        .send_prompt(PromptInput {
            prompt: "/compress".to_owned(),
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
    fn defaults_to_hermes_acp_with_hermes_identity() {
        let harness = HermesHarness::default();
        assert_eq!(harness.id(), "hermes");
        assert_eq!(harness.display_name(), "Hermes");
        assert_eq!(harness.acp().config().command(), Path::new("hermes"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = HermesHarness::with_command("/usr/local/bin/hermes", ["acp", "--verbose"]);
        assert_eq!(harness.id(), "hermes");
        assert_eq!(harness.display_name(), "Hermes");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/hermes")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_hermes_identity() {
        let harness = HermesHarness::from_acp(
            AcpHarness::new("/custom/hermes")
                .arg("acp")
                .env("HERMES_HOME", "/tmp/hermes"),
        );
        assert_eq!(harness.id(), "hermes");
        assert_eq!(harness.display_name(), "Hermes");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/custom/hermes")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("HERMES_HOME")
                .map(String::as_str),
            Some("/tmp/hermes")
        );
    }
}
