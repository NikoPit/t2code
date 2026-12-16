//! JSON-RPC 2.0 client for Vibe's app server, framed as newline-delimited JSON over stdio.
//!
//! The app server answers requests and pushes notifications on the same stream, and it also
//! sends *requests* of its own: a client callback (`callback/call`) arrives as a request whose
//! acknowledgement the server waits for.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use t2code_harness::HarnessError;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The app server loads a Python runtime before it answers `initialize`.
pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);

/// A JSON-RPC request identifier: the server echoes ours back and numbers its own requests.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum RequestId {
    Number(i64),
    Text(String),
}

impl RequestId {
    fn from_value(value: &Value) -> Self {
        match value {
            Value::Number(number) => number
                .as_i64()
                .map(Self::Number)
                .unwrap_or_else(|| Self::Text(number.to_string())),
            Value::String(text) => Self::Text(text.clone()),
            other => Self::Text(other.to_string()),
        }
    }
}

/// A JSON-RPC error returned by the app server, keeping its machine-readable code.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RpcError {
    pub(crate) code: String,
    pub(crate) message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

impl RpcError {
    fn from_value(value: &Value) -> Self {
        Self {
            code: value
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("internal_error")
                .to_owned(),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the app server reported an error")
                .to_owned(),
        }
    }

    /// Returns `true` when `error` is an app-server error carrying `code`.
    pub(crate) fn code_is(error: &anyhow::Error, code: &str) -> bool {
        error
            .downcast_ref::<Self>()
            .is_some_and(|error| error.code == code)
    }

    /// Returns `true` when the app server reported that it holds nothing under that name.
    pub(crate) fn is_not_found(error: &anyhow::Error) -> bool {
        Self::code_is(error, "not_found")
    }
}

/// One message from the app server that is not a response to a client request.
pub(crate) enum Inbound {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: RequestId,
        method: String,
        params: Value,
    },
    /// The app server closed its end of the stream.
    Closed,
}

type Pending = Arc<Mutex<HashMap<RequestId, oneshot::Sender<Result<Value, RpcError>>>>>;

/// A live JSON-RPC connection to one app server process.
pub(crate) struct Connection {
    outbound: mpsc::UnboundedSender<Value>,
    pending: Pending,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    child: Option<Child>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Closing stdin asks the app server to exit; kill it if it lingers, so no orphan
        // keeps a session's tools running after the handle is gone.
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

impl Connection {
    pub(crate) fn spawn_with_inbound(
        command: &Path,
        args: &[String],
        cwd: &Path,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Inbound>)> {
        let mut process = Command::new(command);
        process
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(HarnessError::NotInstalled.into());
            }
            Err(error) => {
                return Err(anyhow!("could not start {}: {error}", command.display()));
            }
        };
        let Some(stdin) = child.stdin.take() else {
            bail!("{} was started without a stdin pipe", command.display());
        };
        let Some(stdout) = child.stdout.take() else {
            bail!("{} was started without a stdout pipe", command.display());
        };
        Ok(Self::start(stdout, stdin, Some(child)))
    }

    /// Connects a connection to already-open streams, which is how tests drive a fake server.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn from_io<R, W>(reader: R, writer: W) -> (Self, mpsc::UnboundedReceiver<Inbound>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::start(reader, writer, None)
    }

    fn start<R, W>(
        reader: R,
        writer: W,
        child: Option<Child>,
    ) -> (Self, mpsc::UnboundedReceiver<Inbound>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();

        tokio::spawn(read_loop(
            reader,
            Arc::clone(&pending),
            inbound_tx,
            Arc::clone(&closed),
        ));
        tokio::spawn(write_loop(writer, outbound_rx));

        (
            Self {
                outbound: outbound_tx,
                pending,
                next_id: AtomicU64::new(0),
                closed,
                child,
            },
            inbound_rx,
        )
    }

    /// Performs the app-server handshake: `initialize`, then the `initialized` notification.
    ///
    /// Refuses a server whose wire protocol is older than the one this harness speaks.
    pub(crate) async fn initialize(&self, cwd: &Path) -> Result<()> {
        let response = self
            .request_with_timeout(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "t2code",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "capabilities": {
                        "callbackKinds": ["approval", "user_input"],
                    },
                    "environment": {
                        "cwd": cwd.to_string_lossy(),
                    },
                }),
                STARTUP_TIMEOUT,
            )
            .await?;
        let version = response
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if version < crate::protocol::PROTOCOL_VERSION {
            bail!(
                "the Vibe app server speaks protocol version {version}, but this harness needs {}",
                crate::protocol::PROTOCOL_VERSION
            );
        }
        self.notify("initialized", json!({}))?;
        Ok(())
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, REQUEST_TIMEOUT)
            .await
    }

    pub(crate) async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HarnessError::Disconnected.into());
        }
        let id = RequestId::Text(format!(
            "client-{}-{}",
            method.replace('/', "-"),
            self.next_id.fetch_add(1, Ordering::Relaxed) + 1
        ));
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending request lock poisoned")
            .insert(id.clone(), reply_tx);
        if let Err(error) = self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })) {
            self.pending
                .lock()
                .expect("pending request lock poisoned")
                .remove(&id);
            return Err(error);
        }
        match timeout(limit, reply_rx).await {
            Err(_) => {
                self.pending
                    .lock()
                    .expect("pending request lock poisoned")
                    .remove(&id);
                Err(HarnessError::Timeout.into())
            }
            Ok(Err(_)) => Err(HarnessError::Disconnected.into()),
            Ok(Ok(Err(error))) => Err(anyhow::Error::new(error)),
            Ok(Ok(Ok(result))) => Ok(result),
        }
    }

    pub(crate) fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    /// Answers a request the app server sent us.
    pub(crate) fn respond(&self, id: &RequestId, result: Value) -> Result<()> {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    /// Refuses a request the app server sent us.
    pub(crate) fn respond_error(&self, id: &RequestId, code: &str, message: &str) {
        let _ = self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }));
    }

    fn send(&self, message: Value) -> Result<()> {
        self.outbound
            .send(message)
            .map_err(|_| HarnessError::Disconnected.into())
    }
}

async fn write_loop<W>(mut writer: W, mut outbound: mpsc::UnboundedReceiver<Value>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(message) = outbound.recv().await {
        let mut line = match serde_json::to_vec(&message) {
            Ok(line) => line,
            Err(_) => continue,
        };
        line.push(b'\n');
        if writer.write_all(&line).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop<R>(
    reader: R,
    pending: Pending,
    inbound: mpsc::UnboundedSender<Inbound>,
    closed: Arc<AtomicBool>,
) where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        route(message, &pending, &inbound);
    }

    closed.store(true, Ordering::Release);
    for (_, reply) in pending
        .lock()
        .expect("pending request lock poisoned")
        .drain()
    {
        let _ = reply.send(Err(RpcError {
            code: "closed".to_owned(),
            message: "the app server stopped responding".to_owned(),
        }));
    }
    let _ = inbound.send(Inbound::Closed);
}

fn route(message: Value, pending: &Pending, inbound: &mpsc::UnboundedSender<Inbound>) {
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str);
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match (id, method) {
        (Some(id), Some(method)) => {
            let _ = inbound.send(Inbound::Request {
                id: RequestId::from_value(&id),
                method: method.to_owned(),
                params,
            });
        }
        (Some(id), None) => {
            let id = RequestId::from_value(&id);
            let Some(sender) = pending
                .lock()
                .expect("pending request lock poisoned")
                .remove(&id)
            else {
                return;
            };
            let outcome = match message.get("error") {
                Some(error) => Err(RpcError::from_value(error)),
                None => Ok(message
                    .get("result")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()))),
            };
            let _ = sender.send(outcome);
        }
        (None, Some(method)) => {
            let _ = inbound.send(Inbound::Notification {
                method: method.to_owned(),
                params,
            });
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{AsyncWriteExt, BufReader, duplex, split};

    use super::*;

    async fn fake_server() -> (
        Connection,
        mpsc::UnboundedReceiver<Inbound>,
        BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        let (client_io, server_io) = duplex(8192);
        let (client_read, client_write) = split(client_io);
        let (server_read, server_write) = split(server_io);
        let (connection, inbound) = Connection::from_io(client_read, client_write);
        (
            connection,
            inbound,
            BufReader::new(server_read),
            server_write,
        )
    }

    async fn read_message(
        lines: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    ) -> Value {
        let mut line = String::new();
        lines.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn correlates_responses_and_reports_request_errors() {
        let (connection, mut inbound, mut lines, mut server) = fake_server().await;

        let server_task = tokio::spawn(async move {
            let request = read_message(&mut lines).await;
            assert_eq!(request["method"], "config/read");
            let reply = json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": { "config": { "defaultModelAlias": "mistral-large-4-0" } },
            });
            server
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();

            let request = read_message(&mut lines).await;
            assert_eq!(request["method"], "session/list");
            let reply = json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": { "code": "not_found", "message": "Session not found: nope", "data": null },
            });
            server
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        });

        let result = connection
            .request("config/read", json!({ "cwd": "/tmp" }))
            .await
            .unwrap();
        assert_eq!(result["config"]["defaultModelAlias"], "mistral-large-4-0");

        let error = connection
            .request("session/list", json!({}))
            .await
            .unwrap_err();
        assert!(RpcError::is_not_found(&error));
        assert_eq!(error.to_string(), "Session not found: nope");

        server_task.await.unwrap();
        assert!(matches!(inbound.recv().await, Some(Inbound::Closed)));
    }

    #[tokio::test]
    async fn forwards_notifications_and_server_requests_by_id() {
        let (connection, mut inbound, mut lines, mut server) = fake_server().await;

        server
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/updated",
                        "params": { "eventId": 7, "sessionId": "s-1", "patch": [] },
                    })
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        server
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "callback/call",
                        "params": {
                            "callback": { "callbackId": "cb-1", "detail": { "kind": "approval" } },
                        },
                    })
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        match inbound.recv().await.expect("a notification") {
            Inbound::Notification { method, params } => {
                assert_eq!(method, "session/updated");
                assert_eq!(params["eventId"], 7);
            }
            _ => panic!("expected a notification"),
        }
        match inbound.recv().await.expect("a request") {
            Inbound::Request { id, method, params } => {
                assert_eq!(id, RequestId::Number(4));
                assert_eq!(method, "callback/call");
                connection
                    .respond(
                        &id,
                        json!({ "callbackId": params["callback"]["callbackId"], "accepted": true }),
                    )
                    .unwrap();
            }
            _ => panic!("expected a request"),
        }

        let ack = read_message(&mut lines).await;
        assert_eq!(ack["id"], 4);
        assert_eq!(ack["result"]["callbackId"], "cb-1");
        assert_eq!(ack["result"]["accepted"], true);
    }

    #[tokio::test]
    async fn reports_a_closed_stream_to_pending_requests() {
        let (connection, mut inbound, lines, server) = fake_server().await;
        drop(lines);
        drop(server);

        let error = connection
            .request("session/read", json!({}))
            .await
            .unwrap_err();
        assert_eq!(crate::session::normalize(error), HarnessError::Disconnected);
        assert!(matches!(inbound.recv().await, Some(Inbound::Closed)));
    }
}
