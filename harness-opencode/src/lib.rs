//! OpenCode harness implemented as a thin wrapper over `t2code-harness-acp`.

t2code_harness_acp::define_acp_harness! {
    /// OpenCode exposed through its Agent Client Protocol (ACP) adapter (`opencode acp`).
    pub struct OpenCodeHarness {
        id: "opencode",
        display_name: "OpenCode",
        default_command: "opencode",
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
    fn defaults_to_opencode_acp_with_opencode_identity() {
        let harness = OpenCodeHarness::default();
        assert_eq!(harness.id(), "opencode");
        assert_eq!(harness.display_name(), "OpenCode");
        assert_eq!(harness.acp().config().command(), Path::new("opencode"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness =
            OpenCodeHarness::with_command("/usr/local/bin/opencode", ["acp", "--print-logs"]);
        assert_eq!(harness.id(), "opencode");
        assert_eq!(harness.display_name(), "OpenCode");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/opencode")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--print-logs"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_opencode_identity() {
        let harness = OpenCodeHarness::from_acp(
            AcpHarness::new("/custom/opencode")
                .arg("acp")
                .env("OPENCODE_CONFIG", "/tmp/opencode.json"),
        );
        assert_eq!(harness.id(), "opencode");
        assert_eq!(harness.display_name(), "OpenCode");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/custom/opencode")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("OPENCODE_CONFIG")
                .map(String::as_str),
            Some("/tmp/opencode.json")
        );
    }
}
