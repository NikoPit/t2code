//! A scripted HTTP server, with server-sent events, used by this crate's tests.
//!
//! It listens on an ephemeral loopback port so tests never race for a fixed one, records every
//! request it receives, and lets a test push events onto any open `/event` stream.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{broadcast, watch},
    time::{sleep, timeout},
};

const HEALTH_PATH: &str = "/global/health";

/// One request the mock server received.
#[derive(Clone, Debug, Default)]
pub(crate) struct RecordedRequest {
    pub(crate) method: String,
    /// Path without its query string.
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Option<Value>,
}

impl RecordedRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// What the mock server answers for one route.
#[derive(Clone, Debug)]
pub(crate) enum MockReply {
    Json {
        status: u16,
        body: Value,
        chunked: bool,
    },
    NoContent,
    Events,
}

impl MockReply {
    pub(crate) fn json(body: Value) -> Self {
        Self::Json {
            status: 200,
            body,
            chunked: false,
        }
    }

    pub(crate) fn json_status(status: u16, body: Value) -> Self {
        Self::Json {
            status,
            body,
            chunked: false,
        }
    }

    pub(crate) fn chunked_json(body: Value) -> Self {
        Self::Json {
            status: 200,
            body,
            chunked: true,
        }
    }

    pub(crate) fn no_content() -> Self {
        Self::NoContent
    }

    pub(crate) fn events() -> Self {
        Self::Events
    }
}

/// Builds a [`MockServer`] with a route table.
pub(crate) struct MockServerBuilder {
    routes: Vec<(String, String, MockReply)>,
}

impl MockServerBuilder {
    pub(crate) fn route(mut self, method: &str, path: &str, reply: MockReply) -> Self {
        self.routes
            .push((method.to_ascii_uppercase(), path.to_owned(), reply));
        self
    }

    pub(crate) async fn start(self) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (events, _) = broadcast::channel(64);
        let (closing, _) = watch::channel(false);
        let state = Arc::new(State {
            routes: self.routes,
            requests: Mutex::new(Vec::new()),
            events,
            closing,
            subscribers: AtomicUsize::new(0),
        });

        let listening = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&listening);
                tokio::spawn(async move {
                    state.serve(stream).await;
                });
            }
        });

        MockServer { port, state }
    }
}

struct State {
    routes: Vec<(String, String, MockReply)>,
    requests: Mutex<Vec<RecordedRequest>>,
    events: broadcast::Sender<String>,
    closing: watch::Sender<bool>,
    subscribers: AtomicUsize,
}

impl State {
    async fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream);
        let Some(request) = read_request(&mut reader).await else {
            return;
        };
        self.requests.lock().unwrap().push(request.clone());

        let reply = self
            .routes
            .iter()
            .find(|(method, path, _)| *method == request.method && *path == request.path)
            .map(|(_, _, reply)| reply.clone())
            .unwrap_or(MockReply::json_status(
                404,
                serde_json::json!({"message": format!("no route for {} {}", request.method, request.path)}),
            ));

        let mut stream = reader.into_inner();
        match reply {
            MockReply::Json {
                status,
                body,
                chunked,
            } => {
                let payload = serde_json::to_vec(&body).unwrap();
                if chunked {
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let (first, second) = payload.split_at(payload.len() / 2);
                    for chunk in [first, second] {
                        let _ = stream
                            .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                            .await;
                        let _ = stream.write_all(chunk).await;
                        let _ = stream.write_all(b"\r\n").await;
                    }
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                } else {
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&payload).await;
                }
            }
            MockReply::NoContent => {
                let _ = stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await;
            }
            MockReply::Events => {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes()).await;
                let mut events = self.events.subscribe();
                let mut closing = self.closing.subscribe();
                self.subscribers.fetch_add(1, Ordering::SeqCst);
                loop {
                    tokio::select! {
                        changed = closing.changed() => {
                            let _ = changed;
                            // End the chunked body properly, as a server shutting down would.
                            let _ = stream.write_all(b"0\r\n\r\n").await;
                            break;
                        }
                        received = events.recv() => match received {
                            Ok(payload) => {
                                if write_chunk(&mut stream, payload.as_bytes()).await.is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
                self.subscribers.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _ = stream.shutdown().await;
    }
}

/// The mock server a test talks to.
pub(crate) struct MockServer {
    port: u16,
    state: Arc<State>,
}

impl MockServer {
    pub(crate) fn builder() -> MockServerBuilder {
        MockServerBuilder {
            routes: vec![(
                "GET".to_owned(),
                HEALTH_PATH.to_owned(),
                MockReply::json(serde_json::json!({"healthy": true, "version": "1.19.6"})),
            )],
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    /// Requests recorded for one method and path, in arrival order.
    pub(crate) fn requests_to(&self, method: &str, path: &str) -> Vec<RecordedRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request.method == method && request.path == path)
            .collect()
    }

    pub(crate) async fn wait_for_requests(&self, method: &str, path: &str, count: usize) {
        let waiting = async {
            loop {
                if self.requests_to(method, path).len() >= count {
                    return;
                }
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the expected request never arrived");
    }

    /// Pushes one JSON event onto every open event stream.
    pub(crate) async fn send_event(&self, event: Value) {
        // Wait for the session task to subscribe before publishing, so no event is lost.
        let waiting = async {
            while self.state.subscribers.load(Ordering::SeqCst) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(10), waiting)
            .await
            .expect("no event stream was opened");
        let payload = format!("data: {event}\n\n");
        let _ = self.state.events.send(payload);
    }

    /// Closes every open event stream, as a dropped connection would.
    pub(crate) fn close_streams(&self) {
        let _ = self.state.closing.send(true);
    }
}

async fn write_chunk(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    stream
        .write_all(format!("{:x}\r\n", payload.len()).as_bytes())
        .await?;
    stream.write_all(payload).await?;
    stream.write_all(b"\r\n").await
}

async fn read_request(reader: &mut BufReader<TcpStream>) -> Option<RecordedRequest> {
    use tokio::io::AsyncBufReadExt;

    let mut request_line = String::new();
    if timeout(Duration::from_secs(10), reader.read_line(&mut request_line))
        .await
        .ok()?
        .ok()?
        == 0
    {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let target = parts.next()?.to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target, String::new()),
    };

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let headers = headers.into_iter().collect::<HashMap<_, _>>();
    let length = headers
        .get("content-length")
        .and_then(|length| length.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    if length > 0 {
        reader.read_exact(&mut body).await.ok()?;
    }

    Some(RecordedRequest {
        method,
        path,
        query,
        headers: headers.into_iter().collect(),
        body: if length == 0 {
            None
        } else {
            serde_json::from_slice(&body).ok()
        },
    })
}
