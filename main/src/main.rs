use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Parser;
use t2code_config::Config;
use t2code_harness::HarnessRegistry;
use t2code_harness_antigravity::AntigravityHarness;
use t2code_harness_claude_code::ClaudeCodeHarness;
use t2code_harness_codex::CodexHarness;
use t2code_harness_command_code::CommandCodeHarness;
use t2code_harness_dsh::DshHarness;
use t2code_harness_hermes::HermesHarness;
use t2code_harness_mistral_vibe::MistralVibeHarness;
use t2code_harness_omp::OmpHarness;
use t2code_harness_opencode::OpenCodeHarness;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Project directory for the agent.
    #[arg(short = 'C', long, default_value = ".")]
    directory: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let directory = std::fs::canonicalize(&args.directory)
        .with_context(|| format!("could not open {}", args.directory.display()))?;
    ensure!(
        directory.is_dir(),
        "{} is not a directory",
        directory.display()
    );
    let harnesses = HarnessRegistry::default()
        .with_if_installed(CodexHarness::default())
        .with_if_installed(AntigravityHarness::default())
        .with_if_installed(OpenCodeHarness::default())
        .with_if_installed(MistralVibeHarness::default())
        .with_if_installed(OmpHarness::default())
        .with_if_installed(HermesHarness::default())
        .with_if_installed(CommandCodeHarness::default())
        .with_if_installed(DshHarness::default())
        .with_if_installed(ClaudeCodeHarness::default());
    ensure!(!harnesses.is_empty(), "no supported harness is installed");
    t2code_tui::run(directory, harnesses, Config::load()?).await
}

#[cfg(test)]
mod tests {
    use super::Args;
    use clap::Parser;
    use std::path::PathBuf;

    #[test]
    fn parses_directory_short_long_and_default_arguments() {
        let short = Args::try_parse_from(["t2code", "-C", "./project"]).unwrap();
        assert_eq!(short.directory, PathBuf::from("./project"));

        let long = Args::try_parse_from(["t2code", "--directory", "./workspace"]).unwrap();
        assert_eq!(long.directory, PathBuf::from("./workspace"));

        let default = Args::try_parse_from(["t2code"]).unwrap();
        assert_eq!(default.directory, PathBuf::from("."));
    }
}
