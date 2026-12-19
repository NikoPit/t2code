//! Command Code harness implemented as a thin wrapper over `t2code-harness-acp`.

const fn default_command(is_windows: bool) -> &'static str {
    if is_windows { "cmdc" } else { "cmd" }
}

const DEFAULT_COMMAND: &str = default_command(cfg!(windows));

t2code_harness_acp::define_acp_harness! {
    /// Command Code exposed through its Agent Client Protocol (ACP) adapter
    /// (`cmd acp` on Unix, `cmdc acp` on Windows).
    pub struct CommandCodeHarness {
        id: "command-code",
        display_name: "Command Code",
        default_command: DEFAULT_COMMAND,
        default_args: ["acp"],
        permission_modes: None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use t2code_harness::Harness;
    use t2code_harness_acp::AcpHarness;

    use super::*;

    #[test]
    fn defaults_to_platform_command_acp_with_command_code_identity() {
        let harness = CommandCodeHarness::default();
        assert_eq!(harness.id(), "command-code");
        assert_eq!(harness.display_name(), "Command Code");
        assert_eq!(harness.acp().config().command(), Path::new(DEFAULT_COMMAND));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn selects_cmdc_on_windows_and_cmd_otherwise() {
        assert_eq!(default_command(false), "cmd");
        assert_eq!(default_command(true), "cmdc");
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = CommandCodeHarness::with_command("/usr/local/bin/cmd", ["acp", "--verbose"]);
        assert_eq!(harness.id(), "command-code");
        assert_eq!(harness.display_name(), "Command Code");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/cmd")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_command_code_identity() {
        let harness = CommandCodeHarness::from_acp(
            AcpHarness::new("/custom/cmd")
                .arg("acp")
                .env("COMMAND_CODE_API_KEY", "test-key"),
        );
        assert_eq!(harness.id(), "command-code");
        assert_eq!(harness.display_name(), "Command Code");
        assert_eq!(harness.acp().config().command(), Path::new("/custom/cmd"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("COMMAND_CODE_API_KEY")
                .map(String::as_str),
            Some("test-key")
        );
    }
}
