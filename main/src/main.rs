use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Parser;
use t2code_config::Config;
use t2code_harness::HarnessRegistry;
use t2code_harness_antigravity::AntigravityHarness;
use t2code_harness_codex::CodexHarness;
use t2code_harness_command_code::CommandCodeHarness;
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
        .with(CodexHarness::default())
        .with(AntigravityHarness::default())
        .with(OpenCodeHarness::default())
        .with(MistralVibeHarness::default())
        .with(OmpHarness::default())
        .with(HermesHarness::default())
        .with(CommandCodeHarness::default());
    t2code_tui::run(directory, harnesses, Config::load()?).await
}
