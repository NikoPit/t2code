use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Parser;
use t2code_harness_codex::CodexHarness;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Project directory for the agent.
    #[arg(short = 'C', long, default_value = ".")]
    directory: PathBuf,

    /// Codex ACP adapter executable.
    #[arg(long, value_name = "PATH", default_value = "codex-acp")]
    codex_acp: String,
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
    let harness = CodexHarness::with_command(args.codex_acp, std::iter::empty::<String>());
    t2code_tui::run(directory, harness).await
}
