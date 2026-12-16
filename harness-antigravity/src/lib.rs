//! Antigravity harness implemented as a thin wrapper over `t2code-harness-acp`.

t2code_harness_acp::define_acp_harness! {
    /// Antigravity exposed through its Agent Client Protocol (ACP) adapter (`agy acp`).
    pub struct AntigravityHarness {
        id: "antigravity",
        display_name: "Antigravity",
        default_command: "agy",
        default_args: ["acp"],
        version_requirement: any,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use t2code_harness::Harness;
    use t2code_harness_acp::AcpHarness;

    use super::*;

    #[test]
    fn defaults_to_agy_acp_with_antigravity_identity() {
        let harness = AntigravityHarness::default();
        assert_eq!(harness.id(), "antigravity");
        assert_eq!(harness.display_name(), "Antigravity");
        assert_eq!(harness.acp().config().command(), Path::new("agy"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = AntigravityHarness::with_command(
            "/Applications/Gemini.app/Contents/Helpers/agy",
            ["acp", "--sandbox"],
        );
        assert_eq!(harness.id(), "antigravity");
        assert_eq!(harness.display_name(), "Antigravity");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/Applications/Gemini.app/Contents/Helpers/agy")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--sandbox"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_antigravity_identity() {
        let harness = AntigravityHarness::from_acp(
            AcpHarness::new("/custom/agy")
                .arg("acp")
                .env("GEMINI_API_KEY", "test-key"),
        );
        assert_eq!(harness.id(), "antigravity");
        assert_eq!(harness.display_name(), "Antigravity");
        assert_eq!(harness.acp().config().command(), Path::new("/custom/agy"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("GEMINI_API_KEY")
                .map(String::as_str),
            Some("test-key")
        );
    }
}
