//! Shared ACP process configuration and application harness adapter.

mod backend;
mod models;
mod process;
mod run;
mod transcript;

pub use process::AcpHarness;

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{ContentBlock, ContentChunk, TextContent};
    use serde_json::json;
    use t2code_harness::ThreadMessageContent;

    use crate::{models::model_catalog, process::AcpHarness, transcript::push_text};

    #[test]
    fn builds_agent_process_configuration() {
        let harness = AcpHarness::new("agent")
            .arg("--stdio")
            .env("AGENT_MODE", "test");
        let agent = harness.agent().unwrap();
        assert_eq!(agent.config().command(), std::path::Path::new("agent"));
        assert_eq!(agent.config().arguments(), &["--stdio"]);
        assert_eq!(
            agent.config().environment().get("AGENT_MODE").unwrap(),
            "test"
        );
    }

    #[test]
    fn maps_acp_model_and_effort_options_into_the_harness_catalog() {
        let options = serde_json::from_value(json!([
            {
                "id": "model",
                "name": "Model",
                "type": "select",
                "currentValue": "model-a",
                "category": "model",
                "options": [
                    {"value": "model-a", "name": "Model A"},
                    {"value": "model-b", "name": "Model B"}
                ]
            },
            {
                "id": "reasoning_effort",
                "name": "Reasoning effort",
                "type": "select",
                "currentValue": "medium",
                "category": "thought_level",
                "options": [
                    {"value": "low", "name": "Low"},
                    {"value": "medium", "name": "Medium"}
                ]
            }
        ]))
        .unwrap();

        let catalog = model_catalog(options);
        assert_eq!(catalog.default_settings.model.as_deref(), Some("model-a"));
        assert_eq!(
            catalog.default_settings.reasoning_effort.as_deref(),
            Some("medium")
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].display_name, "Model A");
        assert_eq!(catalog.models[0].reasoning_efforts.len(), 2);
    }

    #[test]
    fn appends_streamed_text_chunks_to_the_same_transcript_message() {
        let mut messages = Vec::new();
        push_text(
            &mut messages,
            ContentChunk::new(ContentBlock::Text(TextContent::new("hello ")))
                .message_id("message-1"),
            false,
        );
        push_text(
            &mut messages,
            ContentChunk::new(ContentBlock::Text(TextContent::new("world")))
                .message_id("message-1"),
            false,
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content,
            ThreadMessageContent::Assistant {
                text: "hello world".to_owned()
            }
        );
    }
}
