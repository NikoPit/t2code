//! Tests that drive the whole harness through a scripted HTTP and event-stream server.
//!
//! Everything except the `real_*` tests, which need an installed `opencode`, runs against
//! [`MockServer`] on an ephemeral loopback port.

use std::{path::PathBuf, time::Duration};

use serde_json::{Value, json};
use t2code_harness::{
    ActivityStatus, AgentActivityKind, AgentStatus, ElicitationAction, ElicitationFieldKind,
    ElicitationMode, ElicitationValue, FollowUpDelivery, Harness, HarnessError, ModelSettings,
    PromptImage, PromptInput, RunEvent, RunOutcome, SessionHandle, ThreadMessageContent,
};

use crate::{
    OpenCodeHarness,
    mock::{MockReply, MockServer},
};

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

fn harness(server: &MockServer) -> OpenCodeHarness {
    OpenCodeHarness::with_command("opencode", ["serve"])
        .with_server_url(&server.url())
        .expect("a valid server url")
}

fn session(id: &str, title: &str, updated: u64) -> Value {
    json!({
        "id": id,
        "slug": id,
        "projectID": "prj_1",
        "directory": "/repo",
        "title": title,
        "version": "1.19.6",
        "time": {"created": updated.saturating_sub(1), "updated": updated}
    })
}

/// Adds the model a session reports, as a session created with a model does.
fn with_model(mut session: Value) -> Value {
    session["model"] = json!({
        "id": "claude-sonnet-4",
        "providerID": "anthropic",
        "variant": "high"
    });
    session
}

fn providers() -> Value {
    json!({
        "providers": [{
            "id": "anthropic",
            "name": "Anthropic",
            "models": {
                "claude-sonnet-4": {
                    "id": "claude-sonnet-4",
                    "name": "Claude Sonnet 4",
                    "variants": {"low": {}, "high": {}}
                }
            }
        }],
        "default": {"anthropic": "claude-sonnet-4"}
    })
}

async fn next_event(handle: &mut SessionHandle) -> RunEvent {
    tokio::time::timeout(EVENT_TIMEOUT, handle.next_event())
        .await
        .expect("an event within the timeout")
        .expect("an open event channel")
}

/// Collects events until the turn finishes, returning them with the outcome.
async fn collect_until_finished(handle: &mut SessionHandle) -> (Vec<RunEvent>, RunOutcome) {
    let mut events = Vec::new();
    loop {
        let event = next_event(handle).await;
        let finished = match &event {
            RunEvent::Finished(outcome) => Some(outcome.clone()),
            _ => None,
        };
        events.push(event);
        if let Some(outcome) = finished {
            return (events, outcome);
        }
    }
}

fn prompt(text: &str) -> PromptInput {
    PromptInput {
        prompt: text.to_owned(),
        images: Vec::new(),
        model_settings: ModelSettings {
            model: Some("anthropic/claude-sonnet-4".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        },
    }
}

#[test]
fn keeps_the_acp_adapter_available_without_being_the_default() {
    let native = OpenCodeHarness::default();
    assert_eq!(native.id(), "opencode");
    assert_eq!(native.display_name(), "OpenCode");

    let acp = crate::OpenCodeAcpHarness::default();
    assert_eq!(acp.id(), "opencode");
    assert_eq!(acp.display_name(), "OpenCode");
    assert_eq!(
        acp.acp().config().command(),
        std::path::Path::new("opencode")
    );
    assert_eq!(acp.acp().config().arguments(), &["acp"]);
}

#[test]
fn rejects_a_server_address_without_a_usable_host_or_port() {
    let error = OpenCodeHarness::default()
        .with_server_url("http://host:not-a-port")
        .unwrap_err();
    assert!(!error.to_string().is_empty());
}

#[tokio::test]
async fn lists_sessions_as_threads_and_skips_archived_and_subagent_ones() {
    let root = with_model(session("ses_1", "Fix the parser", 1_700_000_100_000_u64));
    let mut archived = session("ses_2", "Archived", 1_700_000_200_000_u64);
    archived["time"]["archived"] = json!(1_700_000_300_000_u64);
    let mut child = session("ses_3", "Subagent", 1_700_000_300_000_u64);
    child["parentID"] = json!("ses_1");

    let server = MockServer::builder()
        .route(
            "GET",
            "/session",
            MockReply::json(json!([root.clone(), archived, child])),
        )
        .route("GET", "/session/ses_1", MockReply::json(root))
        .route("GET", "/config/providers", MockReply::json(providers()))
        .start()
        .await;
    let harness = harness(&server);

    let threads = harness.list_threads(&working_dir()).await.unwrap();
    assert_eq!(threads.len(), 1);
    let thread = &threads[0];
    assert_eq!(thread.id, "ses_1");
    assert_eq!(thread.harness_id.as_str(), "opencode");
    assert_eq!(thread.name.as_deref(), Some("Fix the parser"));
    // A listing carries no first message, and fetching one per thread is not worth the requests.
    assert_eq!(thread.preview, "");
    assert_eq!(thread.working_dir, Some(PathBuf::from("/repo")));

    let requests = server.requests_to("GET", "/session");
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].query.contains("directory="),
        "the working directory must be sent per request, got {}",
        requests[0].query
    );
}

#[tokio::test]
async fn lists_models_with_variant_names_as_reasoning_efforts() {
    let server = MockServer::builder()
        .route("GET", "/config/providers", MockReply::json(providers()))
        .start()
        .await;
    let harness = harness(&server);

    let catalog = harness.list_models(&working_dir()).await.unwrap();
    assert_eq!(catalog.models.len(), 1);
    let model = &catalog.models[0];
    assert_eq!(model.id, "anthropic/claude-sonnet-4");
    assert_eq!(model.display_name, "Claude Sonnet 4");
    assert_eq!(
        model
            .reasoning_efforts
            .iter()
            .map(|effort| effort.effort.as_str())
            .collect::<Vec<_>>(),
        ["high", "low"]
    );
    // Nothing in the protocol says which variant is the default one.
    assert_eq!(model.default_reasoning_effort, None);
    assert_eq!(
        catalog.default_settings.model.as_deref(),
        Some("anthropic/claude-sonnet-4")
    );
}

#[tokio::test]
async fn creates_a_thread_with_the_selected_model_and_variant() {
    let mut created = with_model(session("ses_new", "", 1_700_000_000_000_u64));
    created["model"]["variant"] = json!("low");
    let server = MockServer::builder()
        .route("POST", "/session", MockReply::json(created))
        .route("GET", "/config/providers", MockReply::json(providers()))
        .start()
        .await;
    let harness = harness(&server);

    let thread = harness
        .create_thread(
            &working_dir(),
            &ModelSettings {
                model: Some("anthropic/claude-sonnet-4".to_owned()),
                reasoning_effort: Some("low".to_owned()),
            },
        )
        .await
        .unwrap();
    assert_eq!(thread.id, "ses_new");
    assert_eq!(thread.title(), "Untitled");
    assert_eq!(thread.model.as_deref(), Some("Claude Sonnet 4"));

    let requests = server.requests_to("POST", "/session");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body.as_ref().unwrap()["model"],
        json!({"id": "claude-sonnet-4", "providerID": "anthropic", "variant": "low"})
    );
}

#[tokio::test]
async fn archives_a_thread_with_an_archive_timestamp() {
    let server = MockServer::builder()
        .route(
            "PATCH",
            "/session/ses_1",
            MockReply::json(session("ses_1", "Old", 1_700_000_000_000_u64)),
        )
        .start()
        .await;
    let harness = harness(&server);

    harness
        .archive_thread(&working_dir(), "ses_1")
        .await
        .unwrap();

    let requests = server.requests_to("PATCH", "/session/ses_1");
    assert_eq!(requests.len(), 1);
    let archived = &requests[0].body.as_ref().unwrap()["time"]["archived"];
    assert!(
        archived.as_u64().is_some_and(|archived| archived > 0),
        "expected a millisecond archive timestamp, got {archived}"
    );
}

#[tokio::test]
async fn ignores_archiving_a_thread_the_server_does_not_know() {
    let server = MockServer::builder()
        .route(
            "PATCH",
            "/session/ses_missing",
            MockReply::json_status(404, json!({"message": "Session not found"})),
        )
        .start()
        .await;
    let harness = harness(&server);
    harness
        .archive_thread(&working_dir(), "ses_missing")
        .await
        .unwrap();
}

#[tokio::test]
async fn loads_thread_history_and_its_title() {
    let server = MockServer::builder()
        .route(
            "GET",
            "/session/ses_1",
            MockReply::json(session("ses_1", "Fix the parser", 1_700_000_100_000_u64)),
        )
        .route(
            "GET",
            "/session/ses_1/message",
            MockReply::chunked_json(json!([
                {
                    "info": {"id": "msg_1", "role": "user"},
                    "parts": [{"id": "prt_1", "type": "text", "text": "why does it fail"}]
                },
                {
                    "info": {"id": "msg_2", "role": "assistant"},
                    "parts": [
                        {"id": "prt_2", "type": "reasoning", "text": "look at the test", "time": {"start": 1, "end": 2}},
                        {"id": "prt_3", "type": "text", "text": "Because the fixture is stale."},
                        {"id": "prt_4", "type": "tool", "callID": "call_1", "tool": "bash",
                         "state": {"status": "completed", "input": {"command": "cargo test"},
                                   "output": "1 test failed", "title": "cargo test",
                                   "metadata": {"exit": 1, "output": "1 test failed"}}}
                    ]
                }
            ])),
        )
        .start()
        .await;
    let harness = harness(&server);

    let loaded = harness.load_thread(&working_dir(), "ses_1").await.unwrap();
    assert_eq!(loaded.title.as_deref(), Some("Fix the parser"));
    assert_eq!(loaded.messages.len(), 4);
    assert!(matches!(
        &loaded.messages[0].content,
        ThreadMessageContent::User { text, .. } if text == "why does it fail"
    ));
    assert!(matches!(
        &loaded.messages[1].content,
        ThreadMessageContent::Activity(activity)
            if matches!(activity.kind, AgentActivityKind::Thinking { .. })
    ));
    assert!(matches!(
        &loaded.messages[2].content,
        ThreadMessageContent::Assistant { text } if text == "Because the fixture is stale."
    ));
    let ThreadMessageContent::Activity(activity) = &loaded.messages[3].content else {
        panic!("expected a command activity");
    };
    assert_eq!(activity.status, Some(ActivityStatus::Completed));
    let AgentActivityKind::CommandExecution {
        command, exit_code, ..
    } = &activity.kind
    else {
        panic!("expected a command execution");
    };
    assert_eq!(command, "cargo test");
    assert_eq!(*exit_code, Some(1));
}

#[tokio::test]
async fn reports_what_the_backend_can_do() {
    let server = MockServer::builder().start().await;
    let capabilities = harness(&server).capabilities(&working_dir()).await.unwrap();
    assert!(capabilities.list_threads);
    assert!(capabilities.archive_thread);
    assert!(capabilities.fork_thread);
    // OpenCode accepts a message while a turn runs, but cannot inject into the running request.
    assert_eq!(
        capabilities.follow_up,
        t2code_harness::FollowUpSupport::Queue
    );
}

#[tokio::test]
async fn runs_a_turn_with_streamed_text_tools_and_an_approval() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route(
            "POST",
            "/session/ses_1/permissions/per_1",
            MockReply::json(json!(true)),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();

    handle.send_prompt(prompt("run the tests")).await.unwrap();
    let requests = server.requests_to("POST", "/session/ses_1/prompt_async");
    assert_eq!(requests.len(), 1);
    let body = requests[0].body.as_ref().unwrap();
    assert_eq!(
        body["parts"][0],
        json!({"type": "text", "text": "run the tests"})
    );
    assert_eq!(
        body["model"],
        json!({"providerID": "anthropic", "modelID": "claude-sonnet-4"})
    );
    assert_eq!(body["variant"], "high");

    // The turn starts working before any part arrives.
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {"id": "prt_1", "type": "text", "text": ""}, "time": 1}
        }))
        .await;
    server
        .send_event(json!({
            "type": "message.part.delta",
            "properties": {"sessionID": "ses_1", "messageID": "msg_2", "partID": "prt_1", "field": "text", "delta": "Running the tests."}
        }))
        .await;
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::AssistantTextDelta { item_id, delta }
            if item_id.as_str() == "prt_1" && delta == "Running the tests."
    ));

    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {
                "id": "prt_2", "type": "tool", "callID": "call_1", "tool": "bash",
                "state": {"status": "running", "input": {"command": "cargo test"}, "title": "cargo test",
                          "time": {"start": 1}}
            },"time": 2}
        }))
        .await;
    let (item_id, activity) = match next_event(&mut handle).await {
        RunEvent::Activity { item_id, activity } => (item_id, activity),
        other => panic!("expected an activity, got {other:?}"),
    };
    assert_eq!(item_id.as_str(), "prt_2");
    assert_eq!(activity.status, Some(ActivityStatus::Running));
    assert!(matches!(
        activity.kind,
        AgentActivityKind::CommandExecution { ref command, .. } if command == "cargo test"
    ));

    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {
                "id": "prt_2", "type": "tool", "callID": "call_1", "tool": "bash",
                "state": {"status": "completed", "input": {"command": "cargo test"},
                          "output": "all good", "title": "cargo test",
                          "metadata": {"exit": 0, "output": "all good"},
                          "time": {"start": 1, "end": 2}}
            },"time": 3}
        }))
        .await;
    let activity = match next_event(&mut handle).await {
        RunEvent::Activity { activity, .. } => activity,
        other => panic!("expected an activity, got {other:?}"),
    };
    assert_eq!(activity.status, Some(ActivityStatus::Completed));
    let AgentActivityKind::CommandExecution {
        output, exit_code, ..
    } = activity.kind
    else {
        panic!("expected a command execution");
    };
    assert_eq!(output.as_deref(), Some("all good"));
    assert_eq!(exit_code, Some(0));

    server
        .send_event(json!({
            "type": "permission.asked",
            "properties": {
                "id": "per_1", "sessionID": "ses_1", "permission": "bash",
                "patterns": ["rm -rf target"], "metadata": {"command": "rm -rf target"}, "always": []
            }
        }))
        .await;
    let approval = match next_event(&mut handle).await {
        RunEvent::ApprovalRequired(request) => request,
        other => panic!("expected an approval request, got {other:?}"),
    };
    assert_eq!(approval.description, "$ rm -rf target");

    handle
        .respond(approval.id.clone(), t2code_harness::ApprovalDecision::Allow)
        .await
        .unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::ApprovalResolved { id } if id == approval.id
    ));
    server
        .wait_for_requests("POST", "/session/ses_1/permissions/per_1", 1)
        .await;
    assert_eq!(
        server.requests_to("POST", "/session/ses_1/permissions/per_1")[0]
            .body
            .as_ref()
            .unwrap()["response"],
        "once"
    );

    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {"id": "prt_1", "type": "text", "text": ""}, "time": 4}
        }))
        .await;
    server
        .send_event(json!({
            "type": "session.idle",
            "properties": {"sessionID": "ses_1"}
        }))
        .await;
    let (_, outcome) = collect_until_finished(&mut handle).await;
    assert_eq!(outcome, RunOutcome::Succeeded);
}

#[tokio::test]
async fn ignores_events_of_other_sessions() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("hello")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_other", "part": {"id": "prt_9", "type": "text", "text": "not mine"}, "time": 1}
        }))
        .await;
    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {"id": "prt_1", "type": "text", "text": "mine"}, "time": 2}
        }))
        .await;
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::AssistantTextDelta { item_id, delta } if item_id.as_str() == "prt_1" && delta == "mine"
    ));
}

#[tokio::test]
async fn keeps_the_prompt_out_of_the_assistant_transcript() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("run the tests")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    // The server also announces the user message it stored and its parts.
    server
        .send_event(json!({
            "type": "message.updated",
            "properties": {"sessionID": "ses_1", "info": {"id": "msg_user", "role": "user"}}
        }))
        .await;
    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {
                "id": "prt_user", "messageID": "msg_user", "type": "text", "text": "run the tests"
            }, "time": 1}
        }))
        .await;
    server
        .send_event(json!({
            "type": "message.updated",
            "properties": {"sessionID": "ses_1", "info": {"id": "msg_assistant", "role": "assistant"}}
        }))
        .await;
    server
        .send_event(json!({
            "type": "message.part.updated",
            "properties": {"sessionID": "ses_1", "part": {
                "id": "prt_answer", "messageID": "msg_assistant", "type": "text", "text": "On it."
            }, "time": 2}
        }))
        .await;

    // Only the assistant part becomes transcript content; the prompt is already on screen.
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::AssistantTextDelta { item_id, delta }
            if item_id.as_str() == "prt_answer" && delta == "On it."
    ));

    server
        .send_event(json!({
            "type": "message.part.delta",
            "properties": {"sessionID": "ses_1", "messageID": "msg_user", "partID": "prt_user", "field": "text", "delta": " again"}
        }))
        .await;
    server
        .send_event(json!({
            "type": "session.idle",
            "properties": {"sessionID": "ses_1"}
        }))
        .await;
    let (events, outcome) = collect_until_finished(&mut handle).await;
    assert_eq!(outcome, RunOutcome::Succeeded);
    assert!(
        events.iter().all(|event| !matches!(
            event,
            RunEvent::AssistantTextDelta { item_id, .. } if item_id.as_str() == "prt_user"
        )),
        "the stored prompt must not stream as a reply, got {events:?}"
    );
}

#[tokio::test]
async fn creates_a_session_for_a_thread_that_was_never_stored() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session",
            MockReply::json(session("ses_new", "Fresh", 1_700_000_000_000_u64)),
        )
        .route(
            "POST",
            "/session/ses_new/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "").await.unwrap();

    handle.send_prompt(prompt("hello")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::ThreadIdChanged(id) if id == "ses_new"
    ));
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::ThreadTitleChanged(Some(title)) if title == "Fresh"
    ));
    server
        .wait_for_requests("POST", "/session/ses_new/prompt_async", 1)
        .await;
}

#[tokio::test]
async fn sends_image_parts_with_a_prompt() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();

    let mut input = prompt("what is this");
    input.images = vec![PromptImage {
        mime_type: "image/png".to_owned(),
        data: std::sync::Arc::from(&b"png"[..]),
    }];
    handle.send_prompt(input).await.unwrap();

    let body = server.requests_to("POST", "/session/ses_1/prompt_async")[0]
        .body
        .clone()
        .unwrap();
    assert_eq!(body["parts"][1]["type"], "file");
    assert_eq!(body["parts"][1]["mime"], "image/png");
    assert_eq!(body["parts"][1]["url"], "data:image/png;base64,cG5n");
}

#[tokio::test]
async fn aborts_the_running_turn_when_the_app_cancels_it() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("POST", "/session/ses_1/abort", MockReply::json(json!(true)))
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle
        .send_prompt(prompt("do something long"))
        .await
        .unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    assert!(handle.cancel_turn());
    let (_, outcome) = collect_until_finished(&mut handle).await;
    assert_eq!(outcome, RunOutcome::Cancelled);
    server
        .wait_for_requests("POST", "/session/ses_1/abort", 1)
        .await;
}

#[tokio::test]
async fn queues_a_follow_up_while_a_turn_runs() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("first")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    handle
        .follow_up(
            "steer-1".to_owned(),
            "also check the docs".to_owned(),
            Vec::new(),
            FollowUpDelivery::Steer,
        )
        .unwrap();
    let event = next_event(&mut handle).await;
    assert!(
        matches!(
            &event,
            RunEvent::FollowUpAccepted { id, text, delivery }
                if id == "steer-1" && text == "also check the docs" && *delivery == FollowUpDelivery::Queue
        ),
        "OpenCode queues the message instead of steering it, got {event:?}"
    );

    server
        .wait_for_requests("POST", "/session/ses_1/prompt_async", 2)
        .await;
    assert_eq!(
        server.requests_to("POST", "/session/ses_1/prompt_async")[1]
            .body
            .as_ref()
            .unwrap()["parts"][0]["text"],
        "also check the docs"
    );
}

#[tokio::test]
async fn rejects_a_follow_up_when_no_turn_is_running() {
    let server = MockServer::builder()
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();

    handle
        .follow_up(
            "steer-1".to_owned(),
            "too early".to_owned(),
            Vec::new(),
            FollowUpDelivery::Queue,
        )
        .unwrap();
    let event = next_event(&mut handle).await;
    assert!(
        matches!(
            &event,
            RunEvent::FollowUpRejected { id, error }
                if id == "steer-1" && !error.to_string().is_empty()
        ),
        "expected a rejection, got {event:?}"
    );
}

#[tokio::test]
async fn fails_the_running_turn_when_the_event_stream_closes() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("work")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    server.close_streams();
    let (events, outcome) = collect_until_finished(&mut handle).await;
    assert_eq!(outcome, RunOutcome::Failed(HarnessError::Disconnected));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RunEvent::Diagnostic(_))),
        "losing the stream should be reported, got {events:?}"
    );
}

#[tokio::test]
async fn propagates_a_failed_prompt_to_the_caller() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::json_status(400, json!({"data": {"message": "model is not available"}})),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();

    let error = handle.send_prompt(prompt("hello")).await.unwrap_err();
    assert!(
        error.to_string().contains("model is not available"),
        "expected the server message, got {error}"
    );
}

#[tokio::test]
async fn asks_a_question_and_returns_the_selected_answers() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route(
            "POST",
            "/question/que_1/reply",
            MockReply::json(json!(true)),
        )
        .route(
            "POST",
            "/question/que_2/reject",
            MockReply::json(json!(true)),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("ask me")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    server
        .send_event(json!({
            "type": "question.asked",
            "properties": {
                "id": "que_1", "sessionID": "ses_1",
                "questions": [{
                    "question": "Which file?", "header": "File",
                    "options": [{"label": "src/lib.rs", "description": "the source"}]
                }]
            }
        }))
        .await;
    let request = match next_event(&mut handle).await {
        RunEvent::ElicitationRequired(request) => request,
        other => panic!("expected an elicitation, got {other:?}"),
    };
    assert_eq!(request.message, "File");
    let ElicitationMode::Form(form) = &request.mode else {
        panic!("expected a form");
    };
    assert_eq!(form.fields[0].name, "question-0");
    assert!(matches!(
        &form.fields[0].kind,
        ElicitationFieldKind::SingleSelect { options, .. } if options[0].value == "src/lib.rs"
    ));

    let mut values = std::collections::BTreeMap::new();
    values.insert(
        "question-0".to_owned(),
        ElicitationValue::String("src/lib.rs".to_owned()),
    );
    handle
        .respond_elicitation(request.id.clone(), ElicitationAction::Accept(values))
        .await
        .unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::ElicitationResolved { id } if id == request.id
    ));
    server
        .wait_for_requests("POST", "/question/que_1/reply", 1)
        .await;
    assert_eq!(
        server.requests_to("POST", "/question/que_1/reply")[0]
            .body
            .as_ref()
            .unwrap()["answers"],
        json!([["src/lib.rs"]])
    );

    server
        .send_event(json!({
            "type": "question.asked",
            "properties": {
                "id": "que_2", "sessionID": "ses_1",
                "questions": [{"question": "Which file?", "header": "File",
                               "options": [{"label": "src/lib.rs", "description": ""}]}]
            }
        }))
        .await;
    let declined = match next_event(&mut handle).await {
        RunEvent::ElicitationRequired(request) => request,
        other => panic!("expected an elicitation, got {other:?}"),
    };
    handle
        .respond_elicitation(declined.id, ElicitationAction::Decline)
        .await
        .unwrap();
    server
        .wait_for_requests("POST", "/question/que_2/reject", 1)
        .await;
}

#[tokio::test]
async fn reports_session_errors_and_finishes_the_turn() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("hello")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    server
        .send_event(json!({
            "type": "session.error",
            "properties": {"sessionID": "ses_1", "error": {"name": "APIError", "data": {"message": "quota exceeded"}}}
        }))
        .await;
    let (events, outcome) = collect_until_finished(&mut handle).await;
    assert!(matches!(
        outcome,
        RunOutcome::Failed(HarnessError::Other(message)) if message == "quota exceeded"
    ));
    assert!(events.iter().any(
        |event| matches!(event, RunEvent::Diagnostic(message) if message == "quota exceeded")
    ));
}

#[tokio::test]
async fn forks_the_session_into_a_new_thread() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/fork",
            MockReply::json(session("ses_2", "Forked", 1_700_000_000_000_u64)),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();

    let forked = handle.fork().await.unwrap();
    assert_eq!(forked, "ses_2");
    server
        .wait_for_requests("POST", "/session/ses_1/fork", 1)
        .await;
}

#[tokio::test]
async fn rejects_a_fork_while_a_turn_runs() {
    let server = MockServer::builder()
        .route(
            "POST",
            "/session/ses_1/prompt_async",
            MockReply::no_content(),
        )
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let mut handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();
    handle.send_prompt(prompt("hello")).await.unwrap();
    assert!(matches!(
        next_event(&mut handle).await,
        RunEvent::Status(AgentStatus::Working)
    ));

    let error = handle.fork().await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<HarnessError>(),
        Some(HarnessError::ThreadBusy)
    ));
}

#[tokio::test]
async fn closes_the_session_without_calling_the_server() {
    let server = MockServer::builder()
        .route("GET", "/event", MockReply::events())
        .start()
        .await;
    let harness = harness(&server);
    let handle = harness.open_session(&working_dir(), "ses_1").await.unwrap();

    handle.close().await;
    // The protocol has no close route, so closing only tears down the stream.
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method == "GET"),
        "closing a session must not send a request, got {:?}",
        server.requests()
    );
}

#[tokio::test]
async fn reports_a_missing_binary_as_not_installed() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let harness = OpenCodeHarness::with_command("t2code-missing-opencode", ["serve"])
        .with_server_url(&format!("http://127.0.0.1:{port}"))
        .unwrap();
    let error = harness.list_threads(&working_dir()).await.unwrap_err();
    assert!(
        HarnessError::is_not_installed(&error),
        "expected a not-installed error, got {error:#}"
    );
}

#[tokio::test]
async fn sends_credentials_when_a_password_is_configured() {
    let server = MockServer::builder()
        .route("GET", "/config/providers", MockReply::json(providers()))
        .start()
        .await;
    let harness = harness(&server)
        .env("OPENCODE_SERVER_PASSWORD", "secret")
        .env("OPENCODE_SERVER_USERNAME", "tester");
    harness.list_models(&working_dir()).await.unwrap();

    let request = &server.requests_to("GET", "/config/providers")[0];
    assert_eq!(
        request.header("authorization"),
        Some(format!("Basic {}", base64_encode("tester:secret")).as_str())
    );
}

fn base64_encode(value: &str) -> String {
    use base64::{Engine as _, prelude::BASE64_STANDARD};
    BASE64_STANDARD.encode(value)
}

fn working_dir() -> PathBuf {
    PathBuf::from("/repo")
}

/// Checks the real `opencode` binary, when one is installed.
fn real_harness() -> Option<OpenCodeHarness> {
    let harness = OpenCodeHarness::default();
    harness.is_installed().then_some(harness)
}

#[tokio::test]
#[ignore = "needs the real opencode binary"]
async fn real_server_lists_models_and_round_trips_a_thread() {
    let Some(harness) = real_harness() else {
        panic!("opencode is not installed");
    };
    let directory = tempfile::tempdir().unwrap();
    let capabilities = harness.capabilities(directory.path()).await.unwrap();
    eprintln!("capabilities: {capabilities:?}");

    let catalog = harness.list_models(directory.path()).await.unwrap();
    eprintln!(
        "list_models: {} models, default {:?}",
        catalog.models.len(),
        catalog.default_settings.model
    );
    assert!(!catalog.models.is_empty(), "expected at least one model");
    let settings = catalog.default_settings.clone();

    let thread = harness
        .create_thread(directory.path(), &settings)
        .await
        .unwrap();
    eprintln!("create_thread: {} ({:?})", thread.id, thread.model);
    assert!(!thread.id.is_empty());

    let threads = harness.list_threads(directory.path()).await.unwrap();
    eprintln!("list_threads: {} threads", threads.len());
    assert!(threads.iter().any(|listed| listed.id == thread.id));

    let loaded = harness
        .load_thread(directory.path(), &thread.id)
        .await
        .unwrap();
    eprintln!(
        "load_thread: title {:?}, {} messages",
        loaded.title,
        loaded.messages.len()
    );
    assert!(loaded.messages.is_empty(), "a new thread has no history");

    harness
        .archive_thread(directory.path(), &thread.id)
        .await
        .unwrap();
    let threads = harness.list_threads(directory.path()).await.unwrap();
    assert!(!threads.iter().any(|listed| listed.id == thread.id));
}

#[tokio::test]
#[ignore = "needs the real opencode binary and provider credentials"]
async fn real_server_runs_a_prompt_turn() {
    let Some(harness) = real_harness() else {
        panic!("opencode is not installed");
    };
    let directory = tempfile::tempdir().unwrap();
    let settings = harness
        .list_models(directory.path())
        .await
        .unwrap()
        .default_settings;
    let thread = harness
        .create_thread(directory.path(), &settings)
        .await
        .unwrap();
    let mut handle = harness
        .open_session(directory.path(), &thread.id)
        .await
        .unwrap();
    handle
        .send_prompt(PromptInput {
            prompt: "Reply with the single word: hello".to_owned(),
            images: Vec::new(),
            model_settings: settings,
        })
        .await
        .unwrap();

    let (events, outcome) = collect_until_finished(&mut handle).await;
    assert_eq!(outcome, RunOutcome::Succeeded);
    assert!(
        events.iter().any(|event| matches!(
            event,
            RunEvent::AssistantTextDelta { .. } | RunEvent::AssistantMessage { .. }
        )),
        "expected streamed assistant text, got {events:?}"
    );

    let loaded = harness
        .load_thread(directory.path(), &thread.id)
        .await
        .unwrap();
    assert!(!loaded.messages.is_empty());
}
