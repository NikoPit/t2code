use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Parser;
use t2code_config::Config;
use t2code_harness::HarnessRegistry;
use t2code_harness_antigravity::AntigravityHarness;
use t2code_harness_codex::CodexHarness;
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
        .with_if_installed(OpenCodeHarness::default());
    ensure!(
        !harnesses.is_empty(),
        "no supported harness is installed (install codex-acp, agy, or opencode)"
    );
    t2code_tui::run(directory, harnesses, Config::load()?).await
}
