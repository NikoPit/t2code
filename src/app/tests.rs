use super::*;
use crate::harness::{
    ApprovalRequest, RunEvent, RunHandle, RunOutcome,
    test_support::{TestHarness, test_thread},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn conversation_app() -> App {
    let mut app = App::new(std::env::temp_dir());
    app.conversation.open(test_thread(), Vec::new());
    app
}

#[tokio::test]
async fn prompts_append_to_the_selected_persistent_thread() {
    let harness = TestHarness::default();
    let mut app = conversation_app();
    assert!(app.submit_prompt("first prompt".to_owned(), &harness).await);
    app.apply_run_event(RunEvent::AssistantMessage {
        item_id: "item-0".to_owned(),
        text: "first answer".to_owned(),
    });
    app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
    assert!(
        app.submit_prompt("second prompt".to_owned(), &harness)
            .await
    );
    app.apply_run_event(RunEvent::AssistantMessage {
        item_id: "item-1".to_owned(),
        text: "second answer".to_owned(),
    });
    assert_eq!(app.conversation.transcript.len(), 4);
    assert_eq!(
        app.conversation.transcript[0].primary_text(),
        "first prompt"
    );
    assert_eq!(
        app.conversation.transcript[1].primary_text(),
        "first answer"
    );
    assert_eq!(
        app.conversation.transcript[2].primary_text(),
        "second prompt"
    );
    assert_eq!(
        app.conversation.transcript[3].primary_text(),
        "second answer"
    );
    assert_eq!(
        &*harness.started_threads.lock().unwrap(),
        &["thread-1", "thread-1"]
    );
}

#[tokio::test]
async fn prompts_use_the_selected_threads_working_directory() {
    let harness = TestHarness::default();
    let app_working_dir = std::path::PathBuf::from("workspace/startup");
    let thread_working_dir = std::path::PathBuf::from("workspace/thread");
    let mut app = App::new(app_working_dir);
    let mut thread = test_thread();
    thread.working_dir = Some(thread_working_dir.clone());
    app.conversation.open(thread, Vec::new());
    assert!(app.submit_prompt("hello".to_owned(), &harness).await);

    assert_eq!(
        &*harness.started_working_dirs.lock().unwrap(),
        &[thread_working_dir]
    );
}

#[tokio::test]
async fn disconnected_run_clears_pending_state_and_stops_polling() {
    let mut app = conversation_app();
    let (events, receiver) = mpsc::channel(1);
    let (approvals, _) = mpsc::channel(1);
    app.conversation.active_run = Some(RunHandle::new(
        receiver,
        CancellationToken::new(),
        approvals,
    ));
    app.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
        id: "approval-1".to_owned(),
        description: "cargo test".to_owned(),
    })));
    app.apply_run_update(Some(RunEvent::Status("Working".to_owned())));
    drop(events);

    let event = app.next_run_event().await;
    assert!(event.is_none());
    app.apply_run_update(event);
    assert!(app.conversation.active_run.is_none());
    assert!(app.conversation.approvals.is_empty());
    let status = app.conversation.status.as_ref().unwrap();
    assert_eq!(status.text, "Agent disconnected without reporting a result");
    assert_eq!(status.kind, status::StatusKind::Error);
    assert!(futures_util::FutureExt::now_or_never(app.next_run_event()).is_none());
}

#[test]
fn failed_run_sets_an_error_status() {
    let mut app = conversation_app();
    app.apply_run_event(RunEvent::Finished(RunOutcome::Failed(
        "Codex could not resume the thread".to_owned(),
    )));

    let status = app.conversation.status.as_ref().unwrap();
    assert_eq!(status.text, "Codex could not resume the thread");
    assert_eq!(status.kind, status::StatusKind::Error);
    assert!(app.conversation.transcript.is_empty());
}

#[test]
fn assistant_deltas_append_and_final_message_replaces_the_streamed_text() {
    let mut app = conversation_app();
    app.apply_run_event(RunEvent::AssistantTextDelta {
        item_id: "item-1".to_owned(),
        delta: "partial".to_owned(),
    });
    app.apply_run_event(RunEvent::AssistantTextDelta {
        item_id: "item-1".to_owned(),
        delta: " response".to_owned(),
    });
    assert_eq!(
        app.conversation.transcript[0].primary_text(),
        "partial response"
    );

    app.apply_run_event(RunEvent::AssistantMessage {
        item_id: "item-1".to_owned(),
        text: "complete response".to_owned(),
    });
    assert_eq!(app.conversation.transcript.len(), 1);
    assert_eq!(
        app.conversation.transcript[0].primary_text(),
        "complete response"
    );
}

#[test]
fn run_can_replace_a_turnless_codex_thread_id() {
    let mut app = conversation_app();
    app.apply_run_event(RunEvent::ThreadIdChanged("persisted-thread".to_owned()));

    assert_eq!(
        app.conversation.current_thread.as_ref().unwrap().id,
        "persisted-thread"
    );
}

#[tokio::test]
async fn prompt_submission_rejects_missing_threads_empty_text_and_overlapping_runs() {
    let harness = TestHarness::default();
    let mut app = App::new(std::env::temp_dir());
    assert!(!app.submit_prompt("hello".to_owned(), &harness).await);
    assert!(app.conversation.transcript.is_empty());

    app.conversation.open(test_thread(), Vec::new());
    assert!(!app.submit_prompt(" \n ".to_owned(), &harness).await);
    assert!(app.conversation.transcript.is_empty());
    assert!(harness.started_prompts.lock().unwrap().is_empty());

    assert!(
        app.submit_prompt("  hello\nworld  ".to_owned(), &harness)
            .await
    );
    assert!(!app.submit_prompt("second".to_owned(), &harness).await);
    assert_eq!(app.conversation.transcript.len(), 1);
    assert_eq!(
        app.conversation.transcript[0].primary_text(),
        "hello\nworld"
    );
    assert_eq!(&*harness.started_prompts.lock().unwrap(), &["hello\nworld"]);
}

#[tokio::test]
async fn thread_operations_load_history_without_terminal_state() {
    let harness = TestHarness::default();
    let mut app = App::new(std::env::temp_dir());
    app.initialize(&harness).await;
    assert_eq!(app.threads.items, vec![test_thread()]);

    app.create_thread(&harness).await.unwrap();
    assert_eq!(app.conversation.current_thread, Some(test_thread()));
    assert!(app.conversation.transcript.is_empty());

    let mut thread = test_thread();
    let working_dir = PathBuf::from("workspace/thread");
    thread.working_dir = Some(working_dir.clone());
    app.open_thread(thread, &harness).await.unwrap();
    assert_eq!(
        app.conversation.transcript[0].primary_text(),
        "Saved prompt"
    );
    assert_eq!(
        &*harness.loaded_threads.lock().unwrap(),
        &[(working_dir, "thread-1".to_owned())]
    );
    assert!(app.threads.status.is_none());
}

#[tokio::test]
async fn approvals_and_cancellation_work_without_terminal_input() {
    use crate::harness::ApprovalDecision;

    let mut app = conversation_app();
    let (_events, receiver) = mpsc::channel(1);
    let (approvals, mut responses) = mpsc::channel(1);
    let cancel = CancellationToken::new();
    app.conversation.active_run = Some(RunHandle::new(receiver, cancel.clone(), approvals));
    app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
        id: "approval-1".to_owned(),
        description: "cargo test".to_owned(),
    }));

    app.respond_to_approval("unknown".to_owned(), ApprovalDecision::Allow)
        .await;
    assert!(responses.try_recv().is_err());
    assert_eq!(app.conversation.approvals.len(), 1);

    app.respond_to_approval("approval-1".to_owned(), ApprovalDecision::Deny)
        .await;
    let response = responses.try_recv().unwrap();
    assert_eq!(response.id, "approval-1");
    assert!(matches!(response.decision, ApprovalDecision::Deny));
    assert!(app.conversation.approvals.is_empty());

    assert!(app.cancel_run());
    assert!(cancel.is_cancelled());
    app.apply_run_event(RunEvent::Finished(RunOutcome::Cancelled));
    assert!(!app.cancel_run());
}
