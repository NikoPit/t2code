//! A minimal HTTP/1.1 client for the loopback `opencode serve` server.
//!
//! The OpenCode server only ever listens on a loopback address over plain HTTP, and the harness
//! needs two things a general-purpose client would not give for free: one byte-level SSE reader and
//! no extra dependency. Every request therefore opens its own connection and asks the server to
//! close it when the response is complete, which keeps response framing simple and stateless.

use std::{fmt::Write as _, time::Duration};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;
use t2code_harness::HarnessError;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};

/// How long to wait for the transport to accept a connection.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a single request may take before it is reported as a timeout.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest payload the SSE reader buffers while looking for a line break.
const MAX_BUFFERED_PAYLOAD: usize = 8 * 1024 * 1024;
/// Read size used when draining a body.
const READ_BYTES: usize = 8192;

/// A loopback server address plus the credentials used for every request to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    host: String,
    port: u16,
    authorization: Option<String>,
}

impl Endpoint {
    pub(crate) fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            authorization: None,
        }
    }

    #[must_use]
    pub(crate) fn with_authorization(mut self, authorization: Option<String>) -> Self {
        self.authorization = authorization;
        self
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// The `Authorization` header value every request carries, when credentials are configured.
    #[cfg(test)]
    pub(crate) fn authorization(&self) -> Option<&str> {
        self.authorization.as_deref()
    }

    /// The base URL this endpoint talks to, for diagnostics.
    pub(crate) fn url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    /// Sends one request and reads its whole response body.
    pub(crate) async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Response> {
        let mut stream = self.open().await?;
        write_request(
            &mut stream,
            &self.host,
            self.port,
            self.authorization.as_deref(),
            method,
            path,
            body,
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let head = read_head(&mut reader).await?;
        let body = timeout(REQUEST_TIMEOUT, read_body(&head, reader))
            .await
            .map_err(|_| HarnessError::Timeout)??;
        Ok(Response {
            status: head.status,
            reason: head.reason,
            body,
        })
    }

    /// Opens a request whose response body is streamed, such as the event stream.
    pub(crate) async fn open_stream(&self, path: &str) -> Result<SseStream> {
        let mut stream = self.open().await?;
        write_request(
            &mut stream,
            &self.host,
            self.port,
            self.authorization.as_deref(),
            "GET",
            path,
            None,
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let head = read_head(&mut reader).await?;
        if !head.is_success() {
            let body = timeout(REQUEST_TIMEOUT, read_body(&head, reader))
                .await
                .map_err(|_| HarnessError::Timeout)??;
            let response = Response {
                status: head.status,
                reason: head.reason,
                body,
            };
            bail!("{}", response.error_message());
        }
        Ok(SseStream {
            body: BodyReader::new(reader, &head),
            buffered: Vec::new(),
            parser: SseParser::default(),
        })
    }

    async fn open(&self) -> Result<TcpStream> {
        let address = (self.host.as_str(), self.port);
        let connected = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| HarnessError::Timeout)?
            .map_err(|error| {
                anyhow::Error::from(HarnessError::Disconnected)
                    .context(format!("could not reach {}", self.url()))
                    .context(error)
            })?;
        let _ = connected.set_nodelay(true);
        Ok(connected)
    }
}

/// A completed HTTP response.
#[derive(Debug)]
pub(crate) struct Response {
    status: u16,
    reason: String,
    body: Vec<u8>,
}

impl Response {
    pub(crate) fn status(&self) -> u16 {
        self.status
    }

    pub(crate) fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub(crate) fn json<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).with_context(|| {
            format!(
                "could not read the body of a {} response: {}",
                self.status,
                self.text()
            )
        })
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Best-effort human-readable error text for a failed request.
    pub(crate) fn error_message(&self) -> String {
        let described = serde_json::from_slice::<Value>(&self.body)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/data/message")
                    .or_else(|| value.get("message"))
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| value.as_str().map(str::to_owned))
            });
        match described {
            Some(message) if !message.trim().is_empty() => {
                format!("{} {}: {message}", self.status, self.reason)
            }
            _ => {
                let body = self.text();
                let body = body.trim();
                if body.is_empty() {
                    format!("{} {}", self.status, self.reason)
                } else {
                    format!("{} {}: {body}", self.status, self.reason)
                }
            }
        }
    }
}

/// One server-sent event read from a streaming response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SseEvent {
    pub(crate) name: Option<String>,
    pub(crate) data: String,
}

/// Accumulates server-sent event lines and yields one event per blank line.
#[derive(Default)]
struct SseParser {
    data: String,
    name: Option<String>,
}

impl SseParser {
    fn push_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.take_event();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value);
            }
            "event" => self.name = Some(value.to_owned()),
            _ => {}
        }
        None
    }

    fn take_event(&mut self) -> Option<SseEvent> {
        if self.data.is_empty() {
            self.name = None;
            return None;
        }
        Some(SseEvent {
            name: self.name.take(),
            data: std::mem::take(&mut self.data),
        })
    }
}

/// Reads server-sent events from a streaming response until the connection closes.
pub(crate) struct SseStream {
    body: BodyReader,
    buffered: Vec<u8>,
    parser: SseParser,
}

impl SseStream {
    /// Returns the next event, or `None` when the server closed the stream.
    pub(crate) async fn next_event(&mut self) -> Result<Option<SseEvent>> {
        loop {
            if let Some(line) = take_line(&mut self.buffered) {
                if let Some(event) = self.parser.push_line(&line) {
                    return Ok(Some(event));
                }
                continue;
            }

            match self.body.next_chunk().await? {
                Some(bytes) => {
                    self.buffered.extend_from_slice(&bytes);
                    if self.buffered.len() > MAX_BUFFERED_PAYLOAD {
                        bail!(
                            "the event stream sent more than {MAX_BUFFERED_PAYLOAD} bytes without a line break"
                        );
                    }
                }
                None => {
                    if !self.buffered.is_empty() {
                        let line = String::from_utf8_lossy(&self.buffered).into_owned();
                        self.buffered.clear();
                        let line = line.trim_end_matches(['\r', '\n']);
                        if let Some(event) = self.parser.push_line(line) {
                            return Ok(Some(event));
                        }
                    }
                    return Ok(self.parser.take_event());
                }
            }
        }
    }
}

fn take_line(buffered: &mut Vec<u8>) -> Option<String> {
    let position = buffered.iter().position(|byte| *byte == b'\n')?;
    let mut line = buffered.drain(..=position).collect::<Vec<u8>>();
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Some(String::from_utf8_lossy(&line).into_owned())
}

#[derive(Debug, Clone, Copy)]
enum Framing {
    Length,
    Chunked,
    UntilEof,
}

struct Head {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

async fn write_request(
    stream: &mut TcpStream,
    host: &str,
    port: u16,
    authorization: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<()> {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json, text/event-stream\r\n"
    );
    if let Some(authorization) = authorization {
        let _ = write!(request, "Authorization: {authorization}\r\n");
    }
    let body = match body {
        Some(body) => Some(serde_json::to_vec(body).context("could not encode the request body")?),
        None => None,
    };
    if let Some(body) = &body {
        request.push_str("Content-Type: application/json\r\n");
        let _ = write!(request, "Content-Length: {}\r\n", body.len());
    }
    request.push_str("\r\n");

    let written = timeout(REQUEST_TIMEOUT, async {
        stream.write_all(request.as_bytes()).await?;
        if let Some(body) = &body {
            stream.write_all(body).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| HarnessError::Timeout)?;
    written.map_err(|error| {
        anyhow::Error::from(HarnessError::Disconnected)
            .context("the request could not be sent")
            .context(error)
    })
}

async fn read_head(reader: &mut BufReader<TcpStream>) -> Result<Head> {
    let mut status_line = String::new();
    let read = timeout(REQUEST_TIMEOUT, reader.read_line(&mut status_line))
        .await
        .map_err(|_| HarnessError::Timeout)??;
    if read == 0 {
        bail!("{}", HarnessError::Disconnected);
    }
    let status_line = status_line.trim_end();
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        bail!("the server did not send an HTTP response ({status_line})");
    }
    let status = parts
        .next()
        .and_then(|status| status.parse::<u16>().ok())
        .with_context(|| format!("could not read the response status ({status_line})"))?;
    let reason = parts.next().unwrap_or_default().to_owned();

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let read = timeout(REQUEST_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| HarnessError::Timeout)??;
        if read == 0 {
            bail!("{}", HarnessError::Disconnected);
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    Ok(Head {
        status,
        reason,
        headers,
    })
}

async fn read_body(head: &Head, reader: BufReader<TcpStream>) -> Result<Vec<u8>> {
    let mut body = BodyReader::new(reader, head);
    let mut collected = Vec::new();
    while let Some(chunk) = body.next_chunk().await? {
        collected.extend_from_slice(&chunk);
    }
    Ok(collected)
}

struct BodyReader {
    reader: BufReader<TcpStream>,
    framing: Framing,
    remaining: u64,
    finished: bool,
}

impl BodyReader {
    fn new(reader: BufReader<TcpStream>, head: &Head) -> BodyReader {
        let chunked = head
            .header("transfer-encoding")
            .is_some_and(|encoding| encoding.to_ascii_lowercase().contains("chunked"));
        let (framing, remaining) = if chunked {
            (Framing::Chunked, 0)
        } else {
            match head
                .header("content-length")
                .and_then(|length| length.parse::<u64>().ok())
            {
                Some(length) => (Framing::Length, length),
                None => (Framing::UntilEof, 0),
            }
        };
        BodyReader {
            reader,
            framing,
            remaining,
            finished: matches!(framing, Framing::Length) && remaining == 0,
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        match self.framing {
            Framing::UntilEof => {
                let mut buffer = vec![0; READ_BYTES];
                let read = self.read(&mut buffer).await?;
                if read == 0 {
                    self.finished = true;
                    return Ok(None);
                }
                buffer.truncate(read);
                Ok(Some(buffer))
            }
            Framing::Length => {
                if self.remaining == 0 {
                    self.finished = true;
                    return Ok(None);
                }
                let take = self.remaining.min(READ_BYTES as u64) as usize;
                let mut buffer = vec![0; take];
                let read = self.read(&mut buffer).await?;
                if read == 0 {
                    bail!(
                        "{}",
                        anyhow::Error::from(HarnessError::Disconnected).context(format!(
                            "the connection closed with {} bytes of the response left",
                            self.remaining
                        ))
                    );
                }
                buffer.truncate(read);
                self.remaining -= read as u64;
                Ok(Some(buffer))
            }
            Framing::Chunked => {
                if self.remaining == 0 {
                    let size = self.read_chunk_size().await?;
                    if size == 0 {
                        self.read_trailers().await?;
                        self.finished = true;
                        return Ok(None);
                    }
                    self.remaining = size;
                }
                let take = self.remaining.min(READ_BYTES as u64) as usize;
                let mut buffer = vec![0; take];
                self.reader
                    .read_exact(&mut buffer)
                    .await
                    .context("the connection closed inside a chunk")?;
                self.remaining -= take as u64;
                if self.remaining == 0 {
                    let mut delimiter = [0; 2];
                    self.reader
                        .read_exact(&mut delimiter)
                        .await
                        .context("the connection closed after a chunk")?;
                    if &delimiter != b"\r\n" {
                        bail!("the server sent an unexpected chunk delimiter");
                    }
                }
                Ok(Some(buffer))
            }
        }
    }

    async fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let read = timeout(REQUEST_TIMEOUT, self.reader.read(buffer))
            .await
            .map_err(|_| HarnessError::Timeout)??;
        Ok(read)
    }

    async fn read_chunk_size(&mut self) -> Result<u64> {
        let line = self.read_line().await?;
        let size = line.split(';').next().unwrap_or_default().trim();
        u64::from_str_radix(size, 16)
            .with_context(|| format!("could not read a chunk size ('{size}')"))
    }

    async fn read_trailers(&mut self) -> Result<()> {
        loop {
            if self.read_line().await?.is_empty() {
                return Ok(());
            }
        }
    }

    async fn read_line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        let read = timeout(REQUEST_TIMEOUT, self.reader.read_until(b'\n', &mut line))
            .await
            .map_err(|_| HarnessError::Timeout)??;
        if read == 0 {
            bail!("{}", HarnessError::Disconnected);
        }
        while line
            .last()
            .is_some_and(|byte| *byte == b'\n' || *byte == b'\r')
        {
            line.pop();
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockReply, MockServer};

    #[test]
    fn parses_multi_line_payloads_event_names_and_comments() {
        let mut parser = SseParser::default();
        let lines = [
            "event: message.part.updated",
            "data: {\"a\":",
            "data: 1}",
            "",
            ": keepalive",
            "",
            "data: plain",
            "",
        ];
        let events = lines
            .iter()
            .filter_map(|line| parser.push_line(line))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![
                SseEvent {
                    name: Some("message.part.updated".to_owned()),
                    data: "{\"a\":\n1}".to_owned(),
                },
                SseEvent {
                    name: None,
                    data: "plain".to_owned(),
                },
            ]
        );
        assert_eq!(parser.push_line(""), None);
    }

    #[test]
    fn splits_buffered_lines_and_keeps_an_incomplete_tail() {
        let mut buffered = b"one\r\ntwo\npart".to_vec();
        assert_eq!(take_line(&mut buffered).as_deref(), Some("one"));
        assert_eq!(take_line(&mut buffered).as_deref(), Some("two"));
        assert_eq!(take_line(&mut buffered), None);
        assert_eq!(buffered, b"part");
    }

    #[tokio::test]
    async fn reads_json_and_chunked_responses() {
        let server = MockServer::builder()
            .route(
                "GET",
                "/json",
                MockReply::json(serde_json::json!({"ok": true})),
            )
            .route(
                "GET",
                "/chunked",
                MockReply::chunked_json(serde_json::json!({"chunked": true})),
            )
            .start()
            .await;
        let endpoint = Endpoint::new("127.0.0.1", server.port());

        let json = endpoint.request("GET", "/json", None).await.unwrap();
        assert_eq!(json.status(), 200);
        assert_eq!(
            json.json::<Value>().unwrap(),
            serde_json::json!({"ok": true})
        );

        let chunked = endpoint.request("GET", "/chunked", None).await.unwrap();
        assert_eq!(
            chunked.json::<Value>().unwrap(),
            serde_json::json!({"chunked": true})
        );
    }

    #[tokio::test]
    async fn reports_messages_from_failed_requests() {
        let server = MockServer::builder()
            .route(
                "POST",
                "/boom",
                MockReply::json_status(
                    400,
                    serde_json::json!({"data": {"message": "session is busy"}}),
                ),
            )
            .start()
            .await;
        let endpoint = Endpoint::new("127.0.0.1", server.port());
        let response = endpoint
            .request("POST", "/boom", Some(&serde_json::json!({"parts": []})))
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert!(response.error_message().contains("session is busy"));

        let recorded = server.requests();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].body.is_some());
        assert_eq!(recorded[0].method, "POST");
    }

    #[tokio::test]
    async fn reads_server_sent_events_from_a_chunked_stream() {
        let server = MockServer::builder()
            .route("GET", "/event", MockReply::events())
            .start()
            .await;
        let endpoint = Endpoint::new("127.0.0.1", server.port());
        let mut stream = endpoint.open_stream("/event").await.unwrap();

        server
            .send_event(serde_json::json!({"type": "server.connected"}))
            .await;
        let event = tokio::time::timeout(Duration::from_secs(10), stream.next_event())
            .await
            .unwrap()
            .unwrap()
            .expect("an event");
        assert_eq!(
            serde_json::from_str::<Value>(&event.data).unwrap()["type"],
            "server.connected"
        );

        server
            .send_event(serde_json::json!({"type": "session.idle"}))
            .await;
        let event = tokio::time::timeout(Duration::from_secs(10), stream.next_event())
            .await
            .unwrap()
            .unwrap()
            .expect("a second event");
        assert_eq!(
            serde_json::from_str::<Value>(&event.data).unwrap()["type"],
            "session.idle"
        );
    }

    #[tokio::test]
    async fn treats_a_closed_stream_as_the_end_of_the_stream() {
        let server = MockServer::builder()
            .route("GET", "/event", MockReply::events())
            .start()
            .await;
        let endpoint = Endpoint::new("127.0.0.1", server.port());
        let mut stream = endpoint.open_stream("/event").await.unwrap();
        server.close_streams();
        let next = tokio::time::timeout(Duration::from_secs(10), stream.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next, None);
    }

    #[tokio::test]
    async fn fails_when_nothing_listens_on_the_endpoint() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };

        let endpoint = Endpoint::new("127.0.0.1", port);
        let error = endpoint
            .request("GET", "/global/health", None)
            .await
            .unwrap_err();
        assert!(error.chain().any(|cause| cause.is::<HarnessError>()));
    }
}
