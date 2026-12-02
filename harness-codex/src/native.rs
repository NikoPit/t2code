//! Codex's native catalog retains model labels and deletion, which its ACP
//! adapter does not currently expose.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use codex_codes::{AppServerBuilder, AsyncClient};

pub(super) const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn connect(directory: &Path) -> Result<AsyncClient> {
    tokio::time::timeout(
        STARTUP_TIMEOUT,
        AsyncClient::start_with(AppServerBuilder::new().working_directory(directory)),
    )
    .await
    .context("Codex startup timed out")?
    .context("could not connect to Codex; check that the CLI is installed and logged in")
}
