use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Parser;
use t2code_app::AppSettings;
use t2code_harness_codex::CodexHarness;

mod config;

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
    let config = config::Config::load()?;
    t2code_tui::run(
        directory,
        CodexHarness,
        AppSettings {
            auto_approve_requests: config.auto_approve_requests,
        },
    )
    .await
}
