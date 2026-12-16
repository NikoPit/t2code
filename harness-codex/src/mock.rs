//! In-memory `codex app-server` used by the unit tests.
//!
//! Each test gets a pair of duplex pipes, so the harness code under test runs its real protocol
//! layer against a scripted server without spawning a process or binding a port.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

use crate::{
    CodexHarness, ServerConfig,
    connection::{BoxReader, BoxWriter, ServerHandle, TransportFactory},
};

const PIPE_CAPACITY: usize = 1 << 16;

/// A message the harness sent to the server.
#[derive(Debug)]
pub(crate) enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
    },
    Response {
        id: Value,
        result: Value,
    },
    RequestError {
        id: Value,
        code: i64,
        message: String,
    },
}

/// The server half of an in-memory connection.
pub(crate) struct MockServer {
    reader: BufReader<DuplexStream>,
    writer: DuplexStream,
    next_id: u64,
    queued: VecDeque<Message>,
}

impl MockServer {
    /// Reads the next message the harness sent.
    async fn read(&mut self) -> Message {
        if let Some(message) = self.queued.pop_front() {
            return message;
        }
        let mut line = String::new();
        let read = self
            .reader
            .read_line(&mut line)
            .await
            .expect("reading from the harness");
        assert!(read > 0, "the harness closed the connection unexpectedly");
        let value: Value = serde_json::from_str(&line).expect("the harness sent valid JSON");
        let method = value.get("method").and_then(Value::as_str);
        let id = value.get("id").cloned();
        match (method, id) {
            (Some(method), Some(id)) => Message::Request {
                id,
                method: method.to_owned(),
                params: value.get("params").cloned().unwrap_or(Value::Null),
            },
            (Some(method), None) => Message::Notification {
                method: method.to_owned(),
            },
            (None, Some(id)) => match value.get("error") {
                Some(error) => Message::RequestError {
                    id,
                    code: error
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or_default(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                None => Message::Response {
                    id,
                    result: value.get("result").cloned().unwrap_or(Value::Null),
                },
            },
            (None, None) => panic!("the harness sent a message without a method or id"),
        }
    }

    /// Reads the next message and checks it is a request for `method`, skipping nothing.
    pub(crate) async fn expect_request(&mut self, method: &str) -> (Value, Value) {
        match self.read().await {
            Message::Request {
                id,
                method: actual,
                params,
            } => {
                assert_eq!(actual, method, "unexpected request from the harness");
                (id, params)
            }
            other => panic!("expected `{method}`, got {other:?}"),
        }
    }

    /// Reads the next message and checks it is the notification `method`.
    pub(crate) async fn expect_notification(&mut self, method: &str) {
        match self.read().await {
            Message::Notification { method: actual, .. } => {
                assert_eq!(actual, method, "unexpected notification from the harness")
            }
            other => panic!("expected the `{method}` notification, got {other:?}"),
        }
    }

    /// Reads messages until one is the response to `id`, so server requests can be answered.
    pub(crate) async fn respond_to(&mut self, id: &Value, result: Value) {
        self.writer
            .write_all(format!("{}\n", json!({ "id": id, "result": result })).as_bytes())
            .await
            .expect("writing to the harness");
    }

    pub(crate) async fn respond_error(&mut self, id: &Value, code: i64, message: &str) {
        self.writer
            .write_all(
                format!(
                    "{}\n",
                    json!({ "id": id, "error": { "code": code, "message": message } })
                )
                .as_bytes(),
            )
            .await
            .expect("writing to the harness");
    }

    /// Answers the next request for `method` in one step.
    pub(crate) async fn reply(&mut self, method: &str, result: Value) -> Value {
        let (id, params) = self.expect_request(method).await;
        self.respond_to(&id, result).await;
        params
    }

    /// Answers the next request for `method` with an error.
    pub(crate) async fn fail(&mut self, method: &str, code: i64, message: &str) {
        let (id, _) = self.expect_request(method).await;
        self.respond_error(&id, code, message).await;
    }

    /// Sends a notification to the harness, as the server does while a turn runs.
    pub(crate) async fn notify(&mut self, method: &str, params: Value) {
        self.writer
            .write_all(format!("{}\n", json!({ "method": method, "params": params })).as_bytes())
            .await
            .expect("writing to the harness");
    }

    /// Sends a server-to-client request and returns its id.
    pub(crate) async fn send_request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = json!(1_000 + self.next_id);
        self.writer
            .write_all(
                format!(
                    "{}\n",
                    json!({ "id": id, "method": method, "params": params })
                )
                .as_bytes(),
            )
            .await
            .expect("writing to the harness");
        id
    }

    /// Reads the harness's answer to request `id`.
    pub(crate) async fn await_response(&mut self, id: &Value) -> Value {
        match self.read().await {
            Message::Response { id: actual, result } if actual == *id => result,
            Message::RequestError {
                id: actual,
                code,
                message,
            } if actual == *id => panic!("the harness rejected the request: {code} {message}"),
            other => panic!("expected a response to {id}, got {other:?}"),
        }
    }

    /// Performs the app-server handshake the harness always starts with.
    pub(crate) async fn serve_initialize(&mut self) {
        let params = self
            .reply(
                "initialize",
                json!({
                    "userAgent": "codex/0.177.3",
                    "codexHome": "/tmp/codex-home",
                    "platformFamily": "unix",
                    "platformOs": "macos",
                }),
            )
            .await;
        assert_eq!(params["capabilities"]["experimentalApi"], json!(true));
        self.expect_notification("initialized").await;
    }
}

/// Creates the client/server pipe pair and the one-shot transport the harness will use.
fn transport() -> (TransportFactory, MockServer) {
    let (client_writer, server_reader) = tokio::io::duplex(PIPE_CAPACITY);
    let (server_writer, client_reader) = tokio::io::duplex(PIPE_CAPACITY);
    let client: (BoxReader, BoxWriter) = (Box::pin(client_reader), Box::pin(client_writer));
    let slot = Arc::new(Mutex::new(Some(client)));
    let factory: TransportFactory = Arc::new(move || {
        slot.lock()
            .expect("transport slot poisoned")
            .take()
            .expect("the mock transport was already used")
    });
    (
        factory,
        MockServer {
            reader: BufReader::new(server_reader),
            writer: server_writer,
            next_id: 0,
            queued: VecDeque::new(),
        },
    )
}

/// Returns a harness whose connections end up in the returned scripted server.
pub(crate) fn harness() -> (CodexHarness, MockServer) {
    let (factory, server) = transport();
    let harness = CodexHarness::with_config(ServerConfig::new("codex")).with_transport(factory);
    (harness, server)
}

/// Returns the server handle and script for a session task.
pub(crate) fn session() -> (ServerHandle, MockServer) {
    let (factory, server) = transport();
    (
        ServerHandle::with_transport(ServerConfig::new("codex"), factory),
        server,
    )
}
