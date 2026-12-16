//! Typed wrappers around the OpenCode HTTP routes the harness calls.
//!
//! Every instance route carries the working directory in its `directory` query parameter, which is
//! how the server picks the project a request belongs to.

use std::path::PathBuf;

use anyhow::{Result, bail};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use t2code_harness::PromptImage;

use crate::{
    http::{Endpoint, Response, SseStream},
    protocol::{MessageWithParts, ModelRef, ProviderCatalog, Session},
};

/// One prompt turn: the text, its images, and the model settings to run them with.
pub(crate) struct PromptRequest<'a> {
    pub(crate) text: &'a str,
    pub(crate) images: &'a [PromptImage],
    pub(crate) model: Option<ModelRef>,
    pub(crate) variant: Option<String>,
}

/// A client for one working directory on one server endpoint.
#[derive(Clone, Debug)]
pub(crate) struct Client {
    endpoint: Endpoint,
    working_dir: PathBuf,
}

impl Client {
    pub(crate) fn new(endpoint: Endpoint, working_dir: PathBuf) -> Self {
        Self {
            endpoint,
            working_dir,
        }
    }

    /// Adds the working directory the server should load the instance for.
    fn path(&self, path: &str) -> String {
        let directory = encode_component(&self.working_dir.to_string_lossy());
        if path.contains('?') {
            format!("{path}&directory={directory}")
        } else {
            format!("{path}?directory={directory}")
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self.endpoint.request("GET", &self.path(path), None).await?;
        read(&response, "read the OpenCode server response")
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T> {
        let response = self
            .endpoint
            .request(method, &self.path(path), body)
            .await?;
        read(&response, "read the OpenCode server response")
    }

    async fn send_and_ignore(&self, method: &str, path: &str, body: Option<&Value>) -> Result<()> {
        let response = self
            .endpoint
            .request(method, &self.path(path), body)
            .await?;
        if response.is_success() {
            return Ok(());
        }
        bail!("{}", response.error_message());
    }

    pub(crate) async fn list_sessions(&self) -> Result<Vec<Session>> {
        self.get("/session").await
    }

    pub(crate) async fn session(&self, session_id: &str) -> Result<Session> {
        self.get(&format!("/session/{}", encode_component(session_id)))
            .await
    }

    pub(crate) async fn create_session(
        &self,
        title: Option<&str>,
        model: Option<&ModelRef>,
        variant: Option<&str>,
    ) -> Result<Session> {
        let mut body = serde_json::Map::new();
        if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
            body.insert("title".to_owned(), json!(title));
        }
        if let Some(model) = model {
            body.insert("model".to_owned(), model.to_session_json(variant));
        }
        self.send("POST", "/session", Some(&Value::Object(body)))
            .await
    }

    pub(crate) async fn archive_session(&self, session_id: &str, archived_at: u64) -> Result<()> {
        let body = json!({"time": {"archived": archived_at}});
        let response = self
            .endpoint
            .request(
                "PATCH",
                &self.path(&format!("/session/{}", encode_component(session_id))),
                Some(&body),
            )
            .await?;
        if response.is_success() || response.status() == 404 {
            return Ok(());
        }
        bail!("{}", response.error_message());
    }

    pub(crate) async fn fork_session(&self, session_id: &str) -> Result<Session> {
        self.send(
            "POST",
            &format!("/session/{}/fork", encode_component(session_id)),
            None::<&Value>,
        )
        .await
    }

    pub(crate) async fn messages(&self, session_id: &str) -> Result<Vec<MessageWithParts>> {
        self.get(&format!(
            "/session/{}/message",
            encode_component(session_id)
        ))
        .await
    }

    /// Sends a prompt without waiting for the turn it starts.
    pub(crate) async fn prompt_async(
        &self,
        session_id: &str,
        request: &PromptRequest<'_>,
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert("parts".to_owned(), Value::Array(prompt_parts(request)));
        if let Some(model) = &request.model {
            body.insert("model".to_owned(), model.to_prompt_json());
        }
        if let Some(variant) = request
            .variant
            .as_deref()
            .map(str::trim)
            .filter(|variant| !variant.is_empty())
        {
            body.insert("variant".to_owned(), json!(variant));
        }
        self.send_and_ignore(
            "POST",
            &format!("/session/{}/prompt_async", encode_component(session_id)),
            Some(&Value::Object(body)),
        )
        .await
    }

    pub(crate) async fn abort(&self, session_id: &str) -> Result<()> {
        self.send_and_ignore(
            "POST",
            &format!("/session/{}/abort", encode_component(session_id)),
            None,
        )
        .await
    }

    pub(crate) async fn reply_permission(
        &self,
        session_id: &str,
        permission_id: &str,
        allow: bool,
    ) -> Result<()> {
        let body = json!({"response": if allow { "once" } else { "reject" }});
        let path = format!(
            "/session/{}/permissions/{}",
            encode_component(session_id),
            encode_component(permission_id)
        );
        self.send_and_ignore("POST", &path, Some(&body)).await
    }

    pub(crate) async fn reply_question(
        &self,
        request_id: &str,
        answers: Vec<Vec<String>>,
    ) -> Result<()> {
        let body = json!({"answers": answers});
        let path = format!("/question/{}/reply", encode_component(request_id));
        self.send_and_ignore("POST", &path, Some(&body)).await
    }

    pub(crate) async fn reject_question(&self, request_id: &str) -> Result<()> {
        let path = format!("/question/{}/reject", encode_component(request_id));
        self.send_and_ignore("POST", &path, None).await
    }

    pub(crate) async fn providers(&self) -> Result<ProviderCatalog> {
        self.get("/config/providers").await
    }

    /// Opens the instance event stream.
    pub(crate) async fn events(&self) -> Result<SseStream> {
        self.endpoint.open_stream(&self.path("/event")).await
    }
}

fn read<T: DeserializeOwned>(response: &Response, action: &str) -> Result<T> {
    if !response.is_success() {
        bail!("{}", response.error_message());
    }
    response
        .json::<T>()
        .map_err(|error| error.context(format!("could not {action}")))
}

fn prompt_parts(request: &PromptRequest<'_>) -> Vec<Value> {
    let mut parts = Vec::with_capacity(request.images.len() + 1);
    if !request.text.is_empty() || request.images.is_empty() {
        parts.push(json!({"type": "text", "text": request.text}));
    }
    for (index, image) in request.images.iter().enumerate() {
        let encoded = BASE64_STANDARD.encode(image.data.as_ref());
        parts.push(json!({
            "type": "file",
            "mime": image.mime_type,
            "filename": format!("image-{}.{}", index + 1, image_extension(&image.mime_type)),
            "url": format!("data:{};base64,{encoded}", image.mime_type),
        }));
    }
    parts
}

fn image_extension(mime_type: &str) -> &str {
    match mime_type.rsplit_once('/').map(|(_, extension)| extension) {
        Some("jpeg") => "jpg",
        Some(extension) if !extension.is_empty() => extension,
        _ => "png",
    }
}

/// Percent-encodes everything outside the RFC 3986 unreserved set.
pub(crate) fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(*byte as char);
            }
            _ => {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn encodes_paths_and_query_components() {
        assert_eq!(
            encode_component("/Users/me/my project"),
            "%2FUsers%2Fme%2Fmy%20project"
        );
        assert_eq!(encode_component("ses_abc123"), "ses_abc123");
    }

    #[test]
    fn builds_prompt_parts_for_text_and_images() {
        let image = PromptImage {
            mime_type: "image/png".to_owned(),
            data: Arc::from(&b"png"[..]),
        };
        let request = PromptRequest {
            text: "what is this",
            images: &[image],
            model: None,
            variant: None,
        };
        let parts = prompt_parts(&request);
        assert_eq!(parts[0], json!({"type": "text", "text": "what is this"}));
        assert_eq!(parts[1]["type"], "file");
        assert_eq!(parts[1]["mime"], "image/png");
        assert_eq!(parts[1]["url"], "data:image/png;base64,cG5n");
        assert_eq!(parts[1]["filename"], "image-1.png");

        let images_only = PromptRequest {
            text: "",
            images: &[PromptImage {
                mime_type: "image/jpeg".to_owned(),
                data: Arc::from(&b"jpg"[..]),
            }],
            model: None,
            variant: None,
        };
        let parts = prompt_parts(&images_only);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["filename"], "image-1.jpg");
    }
}
