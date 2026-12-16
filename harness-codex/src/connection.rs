//! Newline-delimited JSON transport for `codex app-server`.
//!
//! The app server speaks JSON-RPC over stdio with two quirks this module handles: messages carry no
//! `"jsonrpc": "2.0"` member, and the handshake is `initialize` followed by a bare `initialized`
//! notification. Requests are correlated by an integer `id`, and the server sends its own requests
//! (approvals and elicitations) on the same stream.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use t2code_harness::HarnessError;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    error::{self, RpcError},
    schema,
};

/// How long the server has to answer a control request.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server has to shut a thread down before the connection is dropped.
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Page size for the paginated thread, turn and item lists.
pub(crate) const PAGE_LIMIT: u32 = 100;

/// A message the server pushed while a connection is open.
pub(crate) enum IncomingMessage {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

/// Boxed transport halves, so tests can hand a connection an in-memory pipe.
#[cfg(test)]
pub(crate) type BoxReader = Pin<Box<dyn AsyncRead + Send>>;
#[cfg(test)]
pub(crate) type BoxWriter = Pin<Box<dyn AsyncWrite + Send>>;
#[cfg(test)]
pub(crate) type TestTransport = (BoxReader, BoxWriter);

#[cfg(test)]
pub(crate) type TransportFactory = Arc<dyn Fn() -> TestTransport + Send + Sync>;

/// Settings for the app-server process.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    command: std::path::PathBuf,
    arguments: Vec<String>,
    environment: std::collections::BTreeMap<String, String>,
}

impl ServerConfig {
    #[must_use]
    pub fn new(command: impl Into<std::path::PathBuf>) -> Self {
        Self {
            command: command.into(),
            arguments: Vec::new(),
            environment: std::collections::BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn args<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.arguments = arguments.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.environment.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn command(&self) -> &std::path::Path {
        &self.command
    }

    #[must_use]
    pub fn arguments(&self) -> &[String] {
        &self.arguments
    }

    #[must_use]
    pub fn environment(&self) -> &std::collections::BTreeMap<String, String> {
        &self.environment
    }
}

/// Everything needed to reach an app server: process settings plus an optional test transport.
#[derive(Clone)]
pub(crate) struct ServerHandle {
    config: ServerConfig,
    #[cfg(test)]
    transport: Option<TransportFactory>,
}

impl ServerHandle {
    pub(crate) fn new(config: ServerConfig) -> Self {
        Self {
            config,
            #[cfg(test)]
            transport: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_transport(config: ServerConfig, transport: TransportFactory) -> Self {
        Self {
            config,
            transport: Some(transport),
        }
    }

    /// Returns whether the configured executable exists on `PATH`.
    pub(crate) fn is_installed(&self) -> bool {
        #[cfg(test)]
        if self.transport.is_some() {
            return true;
        }
        let path = std::env::var_os("PATH");
        which::which_in(
            self.config.command(),
            path.as_deref(),
            std::path::Path::new("."),
        )
        .is_ok()
    }

    /// Starts the server, performs the handshake and returns the open connection.
    pub(crate) async fn connect(&self) -> Result<Connection> {
        if !self.is_installed() {
            bail!(HarnessError::NotInstalled);
        }
        let connection = self.open().await?;
        connection
            .request("initialize", schema::initialize_params())
            .await
            .map_err(error::normalize)?;
        connection.notify("initialized");
        Ok(connection)
    }

    async fn open(&self) -> Result<Connection> {
        #[cfg(test)]
        if let Some(transport) = &self.transport {
            let (reader, writer) = transport();
            return Ok(Connection::start(reader, writer, None));
        }

        let mut command = Command::new(self.config.command());
        command
            .args(self.config.arguments())
            .envs(self.config.environment().iter())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("could not start `{}`", self.config.command().display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("the app server stdin is closed"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("the app server stdout is closed"))?;
        Ok(Connection::start(
            Box::pin(stdout),
            Box::pin(stdin),
            Some(child),
        ))
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

struct ConnectionInner {
    outbound: mpsc::UnboundedSender<Value>,
    pending: Pending,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    incoming: Mutex<Option<mpsc::UnboundedReceiver<IncomingMessage>>>,
}

/// A live app-server connection, shareable across the tasks of one session.
#[derive(Clone)]
pub(crate) struct Connection(Arc<ConnectionInner>);

impl Connection {
    fn start<R, W>(reader: R, writer: W, child: Option<Child>) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (outbound, outbound_rx) = mpsc::unbounded_channel::<Value>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<IncomingMessage>();
        let pending = Arc::new(Mutex::new(HashMap::<
            u64,
            oneshot::Sender<Result<Value, RpcError>>,
        >::new()));

        let reader_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            read_messages(reader, incoming_tx, reader_pending).await;
        });
        tokio::spawn(async move {
            write_messages(writer, outbound_rx).await;
        });

        Self(Arc::new(ConnectionInner {
            outbound,
            pending,
            next_id: AtomicU64::new(0),
            child: Mutex::new(child),
            incoming: Mutex::new(Some(incoming_rx)),
        }))
    }

    /// Takes the stream of server-pushed messages. Only one consumer may hold it.
    pub(crate) fn take_incoming(&self) -> mpsc::UnboundedReceiver<IncomingMessage> {
        self.0
            .incoming
            .lock()
            .expect("incoming lock poisoned")
            .take()
            .expect("the incoming stream was already taken")
    }

    /// Sends a request and waits up to [`REQUEST_TIMEOUT`] for its response.
    pub(crate) async fn request(&self, method: &'static str, params: Value) -> Result<Value> {
        timeout(REQUEST_TIMEOUT, self.start_request(method, params))
            .await
            .unwrap_or_else(|_| Err(HarnessError::Timeout.into()))
    }

    /// Sends a request and returns the future that resolves with its response.
    ///
    /// The future may be dropped: the request stays in flight and its response is discarded.
    pub(crate) fn request_future(
        &self,
        method: &'static str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>> {
        self.request_future_with_timeout(method, params, Some(REQUEST_TIMEOUT))
    }

    /// Like [`Self::request_future`], with no timeout for requests that legitimately take a while.
    pub(crate) fn request_future_unbounded(
        &self,
        method: &'static str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>> {
        self.request_future_with_timeout(method, params, None)
    }

    fn request_future_with_timeout(
        &self,
        method: &'static str,
        params: Value,
        limit: Option<Duration>,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>> {
        let connection = self.clone();
        Box::pin(async move {
            match limit {
                Some(limit) => timeout(limit, connection.start_request(method, params))
                    .await
                    .unwrap_or_else(|_| Err(HarnessError::Timeout.into())),
                None => connection.start_request(method, params).await,
            }
        })
    }

    async fn start_request(&self, method: &'static str, params: Value) -> Result<Value> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (sender, receiver) = oneshot::channel();
        self.0
            .pending
            .lock()
            .expect("pending lock poisoned")
            .insert(id, sender);
        self.send(json!({ "id": id, "method": method, "params": params }))
            .map_err(|_| anyhow::Error::from(HarnessError::Disconnected))?;
        match receiver.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(HarnessError::Disconnected.into()),
        }
    }

    /// Sends a notification, which the server does not answer.
    pub(crate) fn notify(&self, method: &'static str) {
        let _ = self.send(json!({ "method": method }));
    }

    /// Answers a server request.
    pub(crate) fn respond(&self, id: &Value, result: Value) {
        let _ = self.send(json!({ "id": id, "result": result }));
    }

    /// Rejects a server request the harness cannot satisfy.
    pub(crate) fn respond_error(&self, id: &Value, code: i64, message: &str) {
        let _ = self.send(json!({
            "id": id,
            "error": { "code": code, "message": message },
        }));
    }

    /// Stops the server process, if this connection started one.
    pub(crate) fn kill(&self) {
        if let Some(mut child) = self.0.child.lock().expect("child lock poisoned").take() {
            let _ = child.start_kill();
        }
    }

    fn send(&self, message: Value) -> Result<()> {
        self.0
            .outbound
            .send(message)
            .map_err(|_| anyhow!("the app server connection is closed"))
    }
}

impl Drop for ConnectionInner {
    fn drop(&mut self) {
        if let Some(child) = self.child.lock().expect("child lock poisoned").take() {
            let mut child = child;
            let _ = child.start_kill();
        }
    }
}

async fn write_messages<W>(mut writer: W, mut outbound: mpsc::UnboundedReceiver<Value>)
where
    W: AsyncWrite + Send + Unpin + 'static,
{
    while let Some(message) = outbound.recv().await {
        let Ok(mut line) = serde_json::to_string(&message) else {
            continue;
        };
        line.push('\n');
        if writer.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
}

async fn read_messages<R>(
    reader: R,
    incoming: mpsc::UnboundedSender<IncomingMessage>,
    pending: Pending,
) where
    R: AsyncRead + Send + Unpin + 'static,
{
    let mut lines = BufReader::new(reader).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => dispatch(&line, &incoming, &pending),
            Ok(None) => break,
            Err(_) => break,
        }
    }
    for (_, sender) in pending.lock().expect("pending lock poisoned").drain() {
        let _ = sender.send(Err(RpcError::disconnected()));
    }
}

fn dispatch(line: &str, incoming: &mpsc::UnboundedSender<IncomingMessage>, pending: &Pending) {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Some(object) = value.as_object() else {
        return;
    };
    match (object.get("id"), object.get("method")) {
        (Some(id), Some(method)) => {
            let Some(method) = method.as_str() else {
                return;
            };
            let _ = incoming.send(IncomingMessage::Request {
                id: id.clone(),
                method: method.to_owned(),
                params: object.get("params").cloned().unwrap_or(Value::Null),
            });
        }
        (Some(id), None) => {
            let Some(id) = id.as_u64() else {
                return;
            };
            let Some(sender) = pending.lock().expect("pending lock poisoned").remove(&id) else {
                return;
            };
            let result = match object.get("error") {
                Some(error) => Err(parse_error(error)),
                None => Ok(object.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = sender.send(result);
        }
        (None, Some(method)) => {
            let Some(method) = method.as_str() else {
                return;
            };
            let _ = incoming.send(IncomingMessage::Notification {
                method: method.to_owned(),
                params: object.get("params").cloned().unwrap_or(Value::Null),
            });
        }
        (None, None) => {}
    }
}

fn parse_error(value: &Value) -> RpcError {
    RpcError {
        code: value.get("code").and_then(Value::as_i64).unwrap_or(0),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        data: value.get("data").cloned(),
    }
}
