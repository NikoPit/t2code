//! An ACP client that implements t2code's harness interface.
//!
//! The SDK owns JSON-RPC and stdio. A shared connection retains agent sessions
//! between prompts, and each session has its own run, transcript, and approvals.

mod activity;
mod connection;
mod error;
mod history;
mod run;

#[cfg(test)]
mod tests;

use std::{path::Path, sync::Arc};

use agent_client_protocol::v1::schema::*;
use anyhow::{Result, bail};
use async_trait::async_trait;
use t2code_harness::{
    Harness, HarnessThread, RunEvent, RunHandle, RunOutcome, RunRequest, ThreadMessage,
};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use connection::{Connection, Session, request};

/// Configuration and shared connection for an ACP agent executable.
#[derive(Clone)]
pub struct AcpHarness {
    id: &'static str,
    display_name: &'static str,
    command: Arc<Vec<String>>,
    connection: Arc<Mutex<Option<Arc<Connection>>>>,
    steering: Option<fn(&InitializeResponse) -> bool>,
}

impl AcpHarness {
    /// Sets the agent's identity and exact executable arguments, without a shell.
    pub fn new(
        id: &'static str,
        display_name: &'static str,
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let mut command = vec![command.into()];
        command.extend(args.into_iter().map(Into::into));
        Self {
            id,
            display_name,
            command: Arc::new(command),
            connection: Arc::new(Mutex::new(None)),
            steering: None,
        }
    }

    /// Enables the pre-standard `_session/steering` extension for selected agents.
    /// The predicate must check support for the `promptRequired` idle fallback,
    /// which older versions of the extension do not implement.
    pub fn with_steering(mut self, supported: fn(&InitializeResponse) -> bool) -> Self {
        self.steering = Some(supported);
        self
    }

    /// Checks the negotiated ACP session/delete capability.
    pub async fn supports_deletion(&self) -> Result<bool> {
        Ok(self
            .connect()
            .await?
            .capabilities
            .session_capabilities
            .delete
            .is_some())
    }

    async fn connect(&self) -> Result<Arc<Connection>> {
        let mut connection = self.connection.lock().await;
        if let Some(connection) = connection.as_ref()
            && !connection.is_closed()
        {
            return Ok(connection.clone());
        }
        let opened = Arc::new(Connection::open(&self.command).await?);
        *connection = Some(opened.clone());
        Ok(opened)
    }

    /// Releases an idle session before a vendor-specific operation such as deletion.
    /// Closing a session does not delete its saved history.
    pub async fn close_thread(&self, thread_id: &str) -> Result<()> {
        let connection = self.connection.lock().await.clone();
        if let Some(connection) = connection
            && !connection.is_closed()
        {
            connection.close_session(thread_id).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Harness for AcpHarness {
    fn id(&self) -> &'static str {
        self.id
    }

    fn display_name(&self) -> &'static str {
        self.display_name
    }

    async fn list_threads(&self, _working_dir: &Path) -> Result<Vec<HarnessThread>> {
        let connection = self.connect().await?;
        if connection.capabilities.session_capabilities.list.is_none() {
            bail!("{} does not support ACP session/list", self.display_name);
        }
        let mut sessions = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = std::collections::HashSet::new();
        loop {
            let page = request(
                &connection.client,
                ListSessionsRequest::new().cursor(cursor),
            )
            .await?;
            sessions.extend(page.sessions);
            match page.next_cursor {
                Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                Some(_) => bail!("ACP agent returned a repeated session/list cursor"),
                None => break,
            }
        }
        // Keep the agent's ordering. Timestamps may use different UTC offsets.
        Ok(sessions
            .into_iter()
            .map(|session| {
                let title = session.title.filter(|title| !title.trim().is_empty());
                HarnessThread {
                    id: session.session_id.to_string(),
                    preview: title.clone().unwrap_or_default(),
                    name: title,
                    working_dir: Some(session.cwd),
                    model: "unknown".to_owned(),
                    reasoning_effort: "default".to_owned(),
                }
            })
            .collect())
    }

    async fn create_thread(&self, working_dir: &Path) -> Result<HarnessThread> {
        let working_dir = std::fs::canonicalize(working_dir)?;
        let connection = self.connect().await?;
        let response = request(
            &connection.client,
            NewSessionRequest::new(working_dir.clone()),
        )
        .await?;
        let session = connection.session(&response.session_id.to_string());
        session.set_loaded(true);
        let (model, reasoning_effort) =
            connection::model_configuration(response.config_options.as_deref());
        Ok(HarnessThread {
            id: response.session_id.to_string(),
            name: None,
            preview: String::new(),
            working_dir: Some(working_dir),
            model,
            reasoning_effort,
        })
    }

    async fn delete_thread(&self, _working_dir: &Path, thread_id: &str) -> Result<()> {
        let connection = self.connect().await?;
        if connection
            .capabilities
            .session_capabilities
            .delete
            .is_none()
        {
            bail!("{} does not support ACP session/delete", self.display_name);
        }
        let session = connection.session(thread_id);
        let _guard = Session::lock(&session)?;
        request(
            &connection.client,
            DeleteSessionRequest::new(thread_id.to_owned()),
        )
        .await?;
        session.set_loaded(false);
        session.history.lock().unwrap().clear();
        Ok(())
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<Vec<ThreadMessage>> {
        let connection = self.connect().await?;
        let session = connection.session(thread_id);
        let _guard = Session::lock(&session)?;
        connection
            .load_session(&session, working_dir, thread_id)
            .await?;
        Ok(session.history.lock().unwrap().messages())
    }

    async fn start(&self, request: RunRequest) -> Result<RunHandle> {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (approval_tx, approval_rx) = mpsc::channel(8);
        let (follow_up_tx, follow_up_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let harness = self.clone();
        tokio::spawn(async move {
            let result = run::run(
                &harness,
                request,
                &event_tx,
                approval_rx,
                follow_up_rx,
                &run_cancel,
            )
            .await;
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(_) if run_cancel.is_cancelled() => RunOutcome::Cancelled,
                Err(error) => RunOutcome::Failed(error::normalize(error)),
            };
            let _ = event_tx.send(RunEvent::Finished(outcome)).await;
        });
        Ok(RunHandle::new(event_rx, cancel, approval_tx, follow_up_tx))
    }
}
