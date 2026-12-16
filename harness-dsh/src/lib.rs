//! dsh (DeepSeek Harness) harness implemented as a thin wrapper over `t2code-harness-acp`.

t2code_harness_acp::define_acp_harness! {
    /// dsh exposed through its Agent Client Protocol (ACP) adapter (`dsh acp`).
    pub struct DshHarness {
        id: "dsh",
        display_name: "dsh",
        default_command: "dsh",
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
    fn defaults_to_dsh_acp_with_dsh_identity() {
        let harness = DshHarness::default();
        assert_eq!(harness.id(), "dsh");
        assert_eq!(harness.display_name(), "dsh");
        assert_eq!(harness.acp().config().command(), Path::new("dsh"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = DshHarness::with_command("/usr/local/bin/dsh", ["acp", "--verbose"]);
        assert_eq!(harness.id(), "dsh");
        assert_eq!(harness.display_name(), "dsh");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/dsh")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_dsh_identity() {
        let harness = DshHarness::from_acp(
            AcpHarness::new("/custom/dsh")
                .arg("acp")
                .env("DSH_HOME", "/tmp/dsh"),
        );
        assert_eq!(harness.id(), "dsh");
        assert_eq!(harness.display_name(), "dsh");
        assert_eq!(harness.acp().config().command(), Path::new("/custom/dsh"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("DSH_HOME")
                .map(String::as_str),
            Some("/tmp/dsh")
        );
    }
}
