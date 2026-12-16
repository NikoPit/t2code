//! Oh My Pi (`omp`) harness implemented as a thin wrapper over `t2code-harness-acp`.

t2code_harness_acp::define_acp_harness! {
    /// Oh My Pi exposed through its Agent Client Protocol (ACP) adapter (`omp acp`).
    pub struct OmpHarness {
        id: "omp",
        display_name: "omp",
        default_command: "omp",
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
    fn defaults_to_omp_acp_with_omp_identity() {
        let harness = OmpHarness::default();
        assert_eq!(harness.id(), "omp");
        assert_eq!(harness.display_name(), "omp");
        assert_eq!(harness.acp().config().command(), Path::new("omp"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
    }

    #[test]
    fn supports_overriding_adapter_command_and_args() {
        let harness = OmpHarness::with_command("/usr/local/bin/omp", ["acp", "--verbose"]);
        assert_eq!(harness.id(), "omp");
        assert_eq!(harness.display_name(), "omp");
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/omp")
        );
        assert_eq!(harness.acp().config().arguments(), &["acp", "--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_omp_identity() {
        let harness = OmpHarness::from_acp(
            AcpHarness::new("/custom/omp")
                .arg("acp")
                .env("OMP_CONFIG", "/tmp/omp.json"),
        );
        assert_eq!(harness.id(), "omp");
        assert_eq!(harness.display_name(), "omp");
        assert_eq!(harness.acp().config().command(), Path::new("/custom/omp"));
        assert_eq!(harness.acp().config().arguments(), &["acp"]);
        assert_eq!(
            harness
                .acp()
                .config()
                .environment()
                .get("OMP_CONFIG")
                .map(String::as_str),
            Some("/tmp/omp.json")
        );
    }
}
