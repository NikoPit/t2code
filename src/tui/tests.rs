use super::*;
use crate::app::{
    conversation::{TranscriptContent, TranscriptEntry},
    status,
};
use crate::harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, ApprovalRequest,
    HarnessThread, RunHandle, RunOutcome,
    test_support::{TestHarness, test_thread},
};
use crossterm::event::{KeyEvent, MouseEvent, MouseEventKind};
use ratatui::{Terminal, backend::TestBackend, style::Modifier};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn conversation_ui() -> Tui {
    let mut ui = Tui::new(std::env::temp_dir());
    ui.app.conversation.open(test_thread(), Vec::new());
    ui.screen = Screen::Conversation;
    ui
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::empty()))
}

fn mouse_scroll(kind: MouseEventKind) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::empty(),
    })
}

async fn dispatch(ui: &mut Tui, event: Event, harness: &impl Harness) {
    assert!(ui.handle_terminal_event(event, harness).await.is_continue());
}

fn apply_run_event(ui: &mut Tui, event: RunEvent) {
    ui.apply_run_update(Some(event));
}

#[tokio::test]
async fn thread_menu_is_the_default_and_opening_a_thread_loads_its_history() {
    let harness = TestHarness::default();
    let mut ui = Tui::new(std::env::temp_dir());
    assert_eq!(ui.screen, Screen::Threads);
    ui.refresh_threads(&harness).await;
    dispatch(&mut ui, key(KeyCode::Up), &harness).await;
    assert_eq!(ui.threads.selected, 0);
    ui.app.threads.items.push(HarnessThread {
        id: "thread-2".to_owned(),
        ..test_thread()
    });
    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    assert_eq!(ui.threads.selected, 1);
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

    assert_eq!(ui.screen, Screen::Conversation);
    assert_eq!(
        ui.app.conversation.current_thread.as_ref().unwrap().id,
        "thread-2"
    );
    assert_eq!(ui.app.conversation.transcript.len(), 1);
    assert_eq!(
        ui.app.conversation.transcript[0].primary_text(),
        "Saved prompt"
    );
}

#[tokio::test]
async fn left_returns_to_threads_when_the_composer_is_empty() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();

    dispatch(&mut ui, key(KeyCode::Left), &harness).await;

    assert_eq!(ui.screen, Screen::Threads);
}

#[tokio::test]
async fn left_stays_in_the_conversation_when_the_composer_has_text() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();
    ui.conversation.input.insert_str("draft");

    dispatch(&mut ui, key(KeyCode::Left), &harness).await;

    assert_eq!(ui.screen, Screen::Conversation);
    assert_eq!(ui.conversation.input.lines(), &["draft"]);
}

#[tokio::test]
async fn mouse_wheel_scrolls_conversation_history() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();

    dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollUp), &harness).await;
    assert_eq!(ui.conversation.history_scroll, 3);

    dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
    assert_eq!(ui.conversation.history_scroll, 0);
}

#[tokio::test]
async fn mouse_wheel_moves_thread_selection() {
    let harness = TestHarness::default();
    let mut ui = Tui::new(std::env::temp_dir());
    ui.app.threads.items = (0..6)
        .map(|index| HarnessThread {
            id: format!("thread-{index}"),
            name: None,
            preview: String::new(),
            working_dir: Some(std::env::temp_dir()),
        })
        .collect();

    dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
    assert_eq!(ui.threads.selected, 3);

    dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollUp), &harness).await;
    assert_eq!(ui.threads.selected, 0);
}

#[tokio::test]
async fn ctrl_t_toggles_full_activity_details_without_changing_the_prompt() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();
    ui.conversation.input.insert_str("draft");
    let toggle = Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));

    dispatch(&mut ui, toggle.clone(), &harness).await;
    assert!(ui.conversation.full_activity_details);
    assert_eq!(ui.conversation.input.lines(), &["draft"]);

    dispatch(&mut ui, toggle, &harness).await;
    assert!(!ui.conversation.full_activity_details);
    assert_eq!(ui.conversation.input.lines(), &["draft"]);
}

#[tokio::test]
async fn up_and_down_follow_the_grouped_thread_order() {
    let first_dir = std::path::PathBuf::from("work/first");
    let second_dir = std::path::PathBuf::from("work/second");
    let first = HarnessThread {
        id: "first-1".to_owned(),
        name: Some("First one".to_owned()),
        preview: String::new(),
        working_dir: Some(first_dir.clone()),
    };
    let second = HarnessThread {
        id: "second".to_owned(),
        name: Some("Second directory".to_owned()),
        preview: String::new(),
        working_dir: Some(second_dir.clone()),
    };
    let first_again = HarnessThread {
        id: "first-2".to_owned(),
        name: Some("First two".to_owned()),
        preview: String::new(),
        working_dir: Some(first_dir),
    };
    let harness = TestHarness {
        listed_threads: Some(vec![first, second, first_again]),
        ..TestHarness::default()
    };
    let mut ui = Tui::new(std::env::temp_dir());
    ui.refresh_threads(&harness).await;
    assert_eq!(ui.app.threads.items[0].id, "first-1");
    assert_eq!(ui.app.threads.items[1].id, "first-2");
    assert_eq!(ui.app.threads.items[2].id, "second");

    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    assert_eq!(ui.selected_thread().unwrap().id, "first-2");
    dispatch(&mut ui, key(KeyCode::Down), &harness).await;
    assert_eq!(ui.selected_thread().unwrap().id, "second");
    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(
        ui.app.conversation.current_thread.as_ref().unwrap().id,
        "second"
    );
    assert_eq!(
        &*harness.loaded_threads.lock().unwrap(),
        &[(second_dir, "second".to_owned())]
    );
}

#[tokio::test]
async fn creating_a_thread_opens_a_new_empty_conversation() {
    let mut ui = Tui::new(std::env::temp_dir());
    let harness = TestHarness::default();
    dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;

    assert_eq!(ui.screen, Screen::Conversation);
    assert_eq!(
        ui.app.conversation.current_thread.as_ref().unwrap().id,
        "thread-1"
    );
    assert!(ui.app.conversation.transcript.is_empty());

    dispatch(&mut ui, key(KeyCode::Char('n')), &harness).await;
    assert_eq!(ui.conversation.input.lines(), &["n"]);
}

#[tokio::test]
async fn escape_cancels_an_active_run_then_returns_to_threads_when_idle() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();
    let (_events, receiver) = mpsc::channel(1);
    let (approvals, _) = mpsc::channel(1);
    let cancel = CancellationToken::new();
    ui.app.conversation.active_run = Some(RunHandle::new(receiver, cancel.clone(), approvals));

    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert!(cancel.is_cancelled());
    assert_eq!(ui.screen, Screen::Conversation);
    let status = ui.app.conversation.status.as_ref().unwrap();
    assert_eq!(status.text, "Cancelling run");
    assert_eq!(status.kind, status::StatusKind::Info);

    ui.apply_run_update(Some(RunEvent::Finished(RunOutcome::Cancelled)));
    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert_eq!(ui.screen, Screen::Threads);
    assert_eq!(ui.app.threads.items, vec![test_thread()]);

    dispatch(&mut ui, key(KeyCode::Esc), &harness).await;
    assert_eq!(ui.screen, Screen::Threads);
}

#[tokio::test]
async fn approval_input_blocks_the_composer_and_sends_the_selected_decision() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();
    let (_events, receiver) = mpsc::channel(1);
    let (approvals, mut responses) = mpsc::channel(1);
    ui.app.conversation.active_run = Some(RunHandle::new(
        receiver,
        CancellationToken::new(),
        approvals,
    ));

    for (id, answer, decision) in [
        ("allow", 'y', ApprovalDecision::Allow),
        ("deny", 'n', ApprovalDecision::Deny),
    ] {
        ui.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
            id: id.to_owned(),
            description: "cargo test".to_owned(),
        })));
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        dispatch(&mut ui, Event::Paste("ignored".to_owned()), &harness).await;
        dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 5);
        dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 0);
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert_eq!(ui.app.conversation.approvals.len(), 1);

        dispatch(&mut ui, key(KeyCode::Char(answer)), &harness).await;
        let response = responses.try_recv().unwrap();
        assert_eq!(response.id, id);
        assert!(matches!(
            (response.decision, decision),
            (ApprovalDecision::Allow, ApprovalDecision::Allow)
                | (ApprovalDecision::Deny, ApprovalDecision::Deny)
        ));
        assert!(ui.app.conversation.approvals.is_empty());
        assert_eq!(ui.screen, Screen::Conversation);
    }

    dispatch(&mut ui, Event::Paste("next prompt".to_owned()), &harness).await;
    assert_eq!(ui.conversation.input.lines(), &["next prompt"]);
    assert!(harness.started_threads.lock().unwrap().is_empty());
}

#[test]
fn run_status_appears_above_composer_and_errors_are_red() {
    use ratatui::style::Color;

    let mut ui = conversation_ui();
    apply_run_event(&mut ui, RunEvent::Status("Codex is working".to_owned()));
    let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();

    let status_y = 10 - 1 - 3 - 1;
    let status_text = (0..80)
        .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
        .collect::<String>();
    assert!(status_text.starts_with("Codex is working"));
    assert_eq!(
        terminal.backend().buffer()[(0, status_y)].fg,
        Color::DarkGray
    );
    assert!(
        !ui.app
            .conversation
            .transcript
            .iter()
            .any(|entry| entry.primary_text() == "Codex is working")
    );

    apply_run_event(&mut ui, RunEvent::Diagnostic("Codex failed".to_owned()));
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let status_text = (0..80)
        .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
        .collect::<String>();
    assert!(status_text.starts_with("Codex failed"));
    assert_eq!(terminal.backend().buffer()[(0, status_y)].fg, Color::Red);
}

#[tokio::test]
async fn quit_is_global_and_shutdown_cancels_the_active_run() {
    let harness = TestHarness::default();
    let mut ui = Tui::new(std::env::temp_dir());
    let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(
        ui.handle_terminal_event(quit.clone(), &harness)
            .await
            .is_break()
    );
    dispatch(&mut ui, Event::Paste("ignored".to_owned()), &harness).await;
    assert_eq!(ui.conversation.input.lines(), &[""]);

    ui.screen = Screen::Conversation;
    let (events, receiver) = mpsc::channel(1);
    let (approvals, _) = mpsc::channel(1);
    let cancel = CancellationToken::new();
    ui.app.conversation.active_run = Some(RunHandle::new(receiver, cancel.clone(), approvals));
    let run_cancel = cancel.clone();
    let producer = tokio::spawn(async move {
        run_cancel.cancelled().await;
        events
            .send(RunEvent::Finished(RunOutcome::Cancelled))
            .await
            .unwrap();
    });

    assert!(ui.handle_terminal_event(quit, &harness).await.is_break());
    ui.app.shutdown().await;
    producer.await.unwrap();
    assert!(cancel.is_cancelled());
    assert!(ui.app.conversation.active_run.is_none());
}

#[test]
fn thread_screen_lists_threads_without_a_footer() {
    let mut ui = Tui::new(std::env::temp_dir());
    ui.app.threads.items.push(test_thread());
    let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();

    assert!(text.contains("Threads"));
    assert!(text.contains("Test thread"));
    assert!(!text.contains("select"));
    assert!(!text.contains("enter open"));
    assert!(!text.contains("new thread"));
    assert!(!text.contains("ctrl+c quit"));
    assert!(!text.contains("Ask Codex"));
    assert!(!text.contains("shift+enter"));
}

#[test]
fn thread_list_groups_directories_with_a_blank_line_between_groups() {
    use std::path::PathBuf;

    let first_directory = PathBuf::from("work").join("first");
    let second_directory = PathBuf::from("work").join("second");
    let mut ui = Tui::new(std::env::temp_dir());
    ui.app.threads.items = vec![
        HarnessThread {
            id: "first-1".to_owned(),
            name: Some("First one".to_owned()),
            preview: String::new(),
            working_dir: Some(first_directory.clone()),
        },
        HarnessThread {
            id: "second".to_owned(),
            name: Some("Second directory".to_owned()),
            preview: String::new(),
            working_dir: Some(second_directory.clone()),
        },
        HarnessThread {
            id: "first-2".to_owned(),
            name: Some("First two".to_owned()),
            preview: String::new(),
            working_dir: Some(first_directory.clone()),
        },
    ];

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let rows = (0..12)
        .map(|y| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>();

    assert_eq!(rows[1], first_directory.display().to_string());
    assert!(rows[2].contains("First one"));
    assert!(rows[3].contains("First two"));
    assert!(rows[4].is_empty());
    assert_eq!(rows[5], second_directory.display().to_string());
    assert!(rows[6].contains("Second directory"));
}

#[test]
fn long_thread_titles_use_ellipsis_without_wrapping() {
    let mut ui = Tui::new(std::env::temp_dir());
    ui.app.threads.items.push(HarnessThread {
        id: "thread-1".to_owned(),
        name: Some("I traced Ghostty. named".to_owned()),
        preview: String::new(),
        working_dir: Some(std::path::PathBuf::from("x")),
    });
    let mut terminal = Terminal::new(TestBackend::new(13, 8)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let row_text = |row| {
        (0..13)
            .map(|x| terminal.backend().buffer()[(x, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };

    assert_eq!(row_text(2), "  › I trac...");
    assert!(row_text(3).is_empty());
}

#[test]
fn wrapped_transcript_continuations_indent_under_the_marker() {
    let mut ui = conversation_ui();
    ui.app.conversation.transcript.push(TranscriptEntry {
        id: "message-1".to_owned(),
        content: TranscriptContent::Assistant {
            text: "I traced Ghostty. named".to_owned(),
        },
    });
    let mut terminal = Terminal::new(TestBackend::new(13, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let row_text = |row| {
        (0..13)
            .map(|x| terminal.backend().buffer()[(x, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };

    assert_eq!(row_text(0), "• I traced");
    assert_eq!(row_text(1), "  Ghostty.");
    assert_eq!(row_text(2), "  named");
}

#[test]
fn command_output_is_compact_and_grey_by_default() {
    use ratatui::style::Color;

    let mut ui = conversation_ui();
    ui.app.conversation.transcript.push(TranscriptEntry {
        id: "tool-1".to_owned(),
        content: TranscriptContent::Activity(AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::CommandExecution {
                command: "command --a-very-long-argument-that-does-not-wrap".to_owned(),
                output: Some(
                    "first output line\nsecond output line\nthird output line\nfourth output line"
                        .to_owned(),
                ),
                exit_code: Some(0),
            },
        }),
    });
    let mut terminal = Terminal::new(TestBackend::new(30, 14)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let row_text = |row| {
        (0..30)
            .map(|x| terminal.backend().buffer()[(x, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };

    assert!(row_text(0).starts_with("• Ran command"));
    assert!(row_text(0).ends_with("..."));
    assert!(row_text(1).contains("first output line"));
    assert!(row_text(2).contains("second output line"));
    assert_eq!(row_text(3), "  third output line");
    assert_eq!(row_text(4), "  + 1 line (ctrl+t to expand)");
    assert_eq!(terminal.backend().buffer()[(2, 1)].fg, Color::DarkGray);
}

#[test]
fn full_command_activity_shows_all_text_in_the_default_foreground() {
    use ratatui::style::Color;

    let mut ui = conversation_ui();
    ui.conversation.full_activity_details = true;
    ui.app.conversation.transcript.push(TranscriptEntry {
        id: "tool-1".to_owned(),
        content: TranscriptContent::Activity(AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::CommandExecution {
                command: "command --a-very-long-argument-that-wraps-when-full".to_owned(),
                output: Some(
                    "first output line\nsecond output line\nthird output line\nfourth output line"
                        .to_owned(),
                ),
                exit_code: Some(0),
            },
        }),
    });
    let mut terminal = Terminal::new(TestBackend::new(30, 16)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let rows = (0..16)
        .map(|y| {
            (0..30)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>();

    assert!(rows.iter().any(|row| row.contains("fourth output line")));
    let first_output_row = rows
        .iter()
        .position(|row| row.contains("first output line"))
        .unwrap();
    assert_eq!(
        terminal.backend().buffer()[(2, first_output_row as u16)].fg,
        Color::Reset
    );
}

#[test]
fn file_changes_show_paths_by_default_and_diffs_in_full_mode() {
    let activity = || AgentActivity {
        status: Some(ActivityStatus::Completed),
        kind: AgentActivityKind::FileChange {
            changes: vec![crate::harness::FileChange {
                path: "src/main.rs".to_owned(),
                kind: crate::harness::FileChangeKind::Modified,
                diff: "@@ -1 +1 @@\n-old\n+new".to_owned(),
            }],
        },
    };
    let mut ui = conversation_ui();
    ui.app.conversation.transcript.push(TranscriptEntry {
        id: "file-change-1".to_owned(),
        content: TranscriptContent::Activity(activity()),
    });
    let mut terminal = Terminal::new(TestBackend::new(50, 14)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let text = |terminal: &Terminal<TestBackend>| {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };

    assert!(text(&terminal).contains("Edited files"));
    assert!(text(&terminal).contains("Edited src/main.rs"));
    assert!(!text(&terminal).contains("@@ -1 +1 @@"));

    ui.conversation.full_activity_details = true;
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    assert!(text(&terminal).contains("@@ -1 +1 @@"));
    assert!(text(&terminal).contains("+new"));
}

#[test]
fn mcp_calls_are_rendered_as_mcp_activities() {
    let mut ui = conversation_ui();
    ui.app.conversation.transcript.push(TranscriptEntry {
        id: "mcp-call-1".to_owned(),
        content: TranscriptContent::Activity(AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::McpCall {
                server: "docs".to_owned(),
                tool: "search".to_owned(),
                input: serde_json::json!({"query": "rust enum"}),
                output: Some("Found two useful pages".to_owned()),
            },
        }),
    });
    let mut terminal = Terminal::new(TestBackend::new(50, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();

    assert!(text.contains("Called MCP docs.search"));
    assert!(text.contains("Found two useful pages"));
}

#[test]
fn thread_status_is_separate_from_the_list_and_errors_are_red() {
    use ratatui::style::Color;

    let mut ui = Tui::new(std::env::temp_dir());
    ui.app.threads.status = Some(status::StatusMessage::error("Could not load threads"));
    let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();

    let buffer = terminal.backend().buffer();
    let status_y = 7;
    let status_text = (0..80)
        .map(|x| buffer[(x, status_y)].symbol())
        .collect::<String>();
    assert!(status_text.starts_with("Could not load threads"));
    assert_eq!(buffer[(0, status_y)].fg, Color::Red);
    let list_text = (0..80).map(|x| buffer[(x, 1)].symbol()).collect::<String>();
    assert!(list_text.starts_with("No threads"));
    assert!(!list_text.contains("Could not load threads"));
}

#[test]
fn conversation_footer_shows_thread_without_model() {
    let mut ui = conversation_ui();
    let thread_working_dir = std::path::PathBuf::from("workspace/thread");
    ui.app
        .conversation
        .current_thread
        .as_mut()
        .unwrap()
        .working_dir = Some(thread_working_dir.clone());
    let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();

    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(text.contains(&thread_working_dir.display().to_string()));
    assert!(text.contains(" · Test thread"));
    assert!(!text.contains("model"));

    let thread = ui.app.conversation.current_thread.as_mut().unwrap();
    thread.name = None;
    thread.preview.clear();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(text.contains(" · New thread"));
}

#[test]
fn renders_small_terminals_and_approval_details_without_a_real_terminal() {
    let mut ui = conversation_ui();
    apply_run_event(
        &mut ui,
        RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "cargo test".to_owned(),
        }),
    );
    for (width, height) in [(1, 1), (20, 8), (100, 28)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
        if width == 100 {
            let text = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(text.contains("cargo test"));
            assert!(text.contains("Allow once?"));
            assert!(!text.contains("Run output"));
            assert!(!text.contains("t2code"));
            assert!(!text.contains("Enter send"));
            assert!(!text.contains("Prompt"));
            assert_ne!(terminal.backend().buffer()[(0, 0)].symbol(), "┌");
        }
    }
}

#[tokio::test]
async fn prompt_is_not_underlined_and_enter_keys_have_the_requested_actions() {
    let mut ui = conversation_ui();
    ui.conversation.input.insert_str("plain prompt");
    let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    assert!(
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .all(|cell| !cell.modifier.contains(Modifier::UNDERLINED))
    );

    let harness = TestHarness::default();
    dispatch(
        &mut ui,
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
        &harness,
    )
    .await;
    assert_eq!(ui.conversation.input.lines(), &["plain prompt", ""]);
    assert!(harness.started_threads.lock().unwrap().is_empty());

    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(ui.conversation.input.lines(), &[""]);
    assert_eq!(
        ui.app.conversation.transcript[0].primary_text(),
        "plain prompt"
    );
    assert_eq!(&*harness.started_threads.lock().unwrap(), &["thread-1"]);
}

#[test]
fn idle_composer_has_no_placeholder_or_footer() {
    let ui = conversation_ui();
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();

    assert!(!text.contains("Ask Codex to do anything"));
    assert!(!text.contains("enter send"));
    assert!(!text.contains("shift+enter"));
    assert!(!text.contains("ctrl+c quit"));
    assert!(!text.contains("Tab"));
    assert!(!text.contains("queue"));
    assert!(!text.contains("shortcuts"));

    let row_text = |row| {
        (0..100)
            .map(|x| terminal.backend().buffer()[(x, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    assert!(row_text(16).is_empty(), "row 16: {:?}", row_text(16));
    assert!(
        row_text(17).starts_with("›"),
        "row 17: {:?}, row 18: {:?}, row 19: {:?}",
        row_text(17),
        row_text(18),
        row_text(19)
    );
    assert!(row_text(18).is_empty(), "row 18: {:?}", row_text(18));
}

#[test]
fn active_run_composer_has_no_footer_hints() {
    let mut ui = conversation_ui();
    let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();

    let (events, receiver) = mpsc::channel(1);
    let (approvals, _) = mpsc::channel(1);
    ui.app.conversation.active_run = Some(RunHandle::new(
        receiver,
        CancellationToken::new(),
        approvals,
    ));
    drop(events);

    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let text = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();

    assert!(!text.contains("esc interrupt"));
    assert!(!text.contains("ctrl+c quit"));
    assert!(!text.contains("shift+enter"));
    assert!(!text.contains("allow"));
    assert!(!text.contains("deny"));
}

#[test]
fn transcript_marks_every_user_line_without_changing_the_background() {
    use ratatui::style::Color;

    let mut ui = conversation_ui();
    ui.app.conversation.transcript = vec![
        TranscriptEntry {
            id: "user".to_owned(),
            content: TranscriptContent::User {
                text: "inspect the project carefully\n\nkeep errors".to_owned(),
            },
        },
        TranscriptEntry {
            id: "assistant".to_owned(),
            content: TranscriptContent::Assistant {
                text: "I will inspect it.".to_owned(),
            },
        },
    ];
    let mut terminal = Terminal::new(TestBackend::new(22, 12)).unwrap();
    terminal.draw(|frame| crate::tui::draw(frame, &ui)).unwrap();
    let buffer = terminal.backend().buffer();
    let row_text = |y| {
        (0..22)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };

    assert_eq!(row_text(0), "▎ inspect the project");
    assert_eq!(row_text(1), "▎ carefully");
    assert_eq!(row_text(2), "▎");
    assert_eq!(row_text(3), "▎ keep errors");
    assert!(row_text(4).is_empty());
    assert_eq!(row_text(5), "• I will inspect it.");
    assert_eq!(buffer[(0, 5)].fg, Color::DarkGray);
    for y in 0..4 {
        assert_eq!(buffer[(0, y)].fg, Color::Cyan);
        for x in 0..22 {
            assert_eq!(buffer[(x, y)].bg, Color::Reset);
        }
    }
    for y in [0, 1, 3] {
        assert_eq!(buffer[(2, y)].fg, Color::Reset);
        assert!(buffer[(2, y)].modifier.contains(Modifier::BOLD));
    }
}

#[test]
fn transcript_updates_follow_output_without_resetting_display_preferences() {
    let mut ui = conversation_ui();
    ui.conversation.input.insert_str("draft");
    ui.conversation.history_scroll = 10;
    ui.conversation.full_activity_details = true;
    apply_run_event(&mut ui, RunEvent::Status("Working".to_owned()));
    assert_eq!(ui.conversation.history_scroll, 10);

    apply_run_event(
        &mut ui,
        RunEvent::AssistantTextDelta {
            item_id: "assistant-1".to_owned(),
            delta: "Hello".to_owned(),
        },
    );
    assert_eq!(ui.conversation.history_scroll, 0);
    assert_eq!(ui.conversation.input.lines(), &["draft"]);
    assert!(ui.conversation.full_activity_details);
    assert_eq!(ui.app.conversation.transcript[0].primary_text(), "Hello");
}

#[tokio::test]
async fn submitting_during_an_active_run_keeps_the_draft_and_scroll_position() {
    let harness = TestHarness::default();
    let mut ui = conversation_ui();
    assert!(ui.app.submit_prompt("first".to_owned(), &harness).await);
    ui.conversation.input.insert_str("next prompt");
    ui.conversation.history_scroll = 5;

    dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
    assert_eq!(ui.conversation.input.lines(), &["next prompt"]);
    assert_eq!(ui.conversation.history_scroll, 5);
    assert_eq!(&*harness.started_prompts.lock().unwrap(), &["first"]);
}
