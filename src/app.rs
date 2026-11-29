pub(crate) mod conversation;
pub(crate) mod status;
pub(crate) mod threads;

use std::{ops::ControlFlow, path::PathBuf};

use anyhow::Result;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEventKind, KeyModifiers,
    },
    execute,
};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;

use crate::harness::{Harness, RunEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    Threads,
    Conversation,
}

pub(crate) struct App {
    pub working_dir: PathBuf,
    pub screen: Screen,
    pub threads: threads::ThreadsScreen,
    pub conversation: conversation::ConversationScreen,
}

impl App {
    fn new(working_dir: PathBuf) -> Self {
        Self {
            working_dir,
            screen: Screen::Threads,
            threads: threads::ThreadsScreen::new(),
            conversation: conversation::ConversationScreen::new(),
        }
    }

    async fn initialize(&mut self, harness: &impl Harness) {
        self.refresh_threads(harness).await;
    }

    async fn handle_terminal_event(
        &mut self,
        event: Event,
        harness: &impl Harness,
    ) -> ControlFlow<()> {
        if let Event::Key(key) = &event {
            if key.kind != KeyEventKind::Press {
                return ControlFlow::Continue(());
            }
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return ControlFlow::Break(());
            }
        }

        match self.screen {
            Screen::Threads => self.handle_threads_event(event, harness).await,
            Screen::Conversation => self.handle_conversation_event(event, harness).await,
        }
        ControlFlow::Continue(())
    }
}

enum RuntimeInput {
    Terminal(Option<std::result::Result<Event, std::io::Error>>),
    RunUpdate(Option<RunEvent>),
}

pub async fn run(working_dir: PathBuf, harness: impl Harness) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = async {
        execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
        run_terminal(&mut terminal, working_dir, harness).await
    }
    .await;
    let _ = execute!(
        std::io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture
    );
    ratatui::restore();
    result
}

async fn run_terminal(
    terminal: &mut DefaultTerminal,
    working_dir: PathBuf,
    harness: impl Harness,
) -> Result<()> {
    let mut app = App::new(working_dir);
    terminal.draw(|frame| crate::tui::draw(frame, &app))?;
    app.initialize(&harness).await;
    let mut input_events = EventStream::new();

    let result = async {
        loop {
            terminal.draw(|frame| crate::tui::draw(frame, &app))?;

            let event = tokio::select! {
                input = input_events.next() => RuntimeInput::Terminal(input),
                event = app.next_run_event() => RuntimeInput::RunUpdate(event),
            };

            match event {
                RuntimeInput::RunUpdate(event) => app.apply_run_update(event),
                RuntimeInput::Terminal(Some(Ok(event))) => {
                    if app.handle_terminal_event(event, &harness).await.is_break() {
                        break;
                    }
                }
                RuntimeInput::Terminal(Some(Err(error))) => return Err(error.into()),
                RuntimeInput::Terminal(None) => {
                    return Err(anyhow::anyhow!("terminal input stream closed"));
                }
            }
        }
        Ok(())
    }
    .await;

    app.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::conversation::{TranscriptContent, TranscriptEntry};
    use super::*;
    use crate::harness::{
        ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, ApprovalRequest,
        HarnessThread, RunHandle, RunOutcome, RunRequest, ThreadMessage, ThreadMessageContent,
    };
    use async_trait::async_trait;
    use crossterm::event::{KeyEvent, MouseEvent, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend, style::Modifier};
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct TestHarness {
        started_threads: Mutex<Vec<String>>,
        started_working_dirs: Mutex<Vec<std::path::PathBuf>>,
        loaded_threads: Mutex<Vec<(std::path::PathBuf, String)>>,
        listed_threads: Option<Vec<HarnessThread>>,
    }

    fn test_thread() -> HarnessThread {
        HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("Test thread".to_owned()),
            preview: "First prompt".to_owned(),
            working_dir: Some(std::env::temp_dir()),
        }
    }

    fn conversation_app() -> App {
        let mut app = App::new(std::env::temp_dir());
        app.conversation.open(test_thread(), Vec::new());
        app.screen = Screen::Conversation;
        app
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

    async fn dispatch(app: &mut App, event: Event, harness: &impl Harness) {
        assert!(
            app.handle_terminal_event(event, harness)
                .await
                .is_continue()
        );
    }

    #[async_trait]
    impl Harness for TestHarness {
        fn id(&self) -> &'static str {
            "test"
        }

        async fn list_threads(&self, _: &std::path::Path) -> Result<Vec<HarnessThread>> {
            Ok(self
                .listed_threads
                .clone()
                .unwrap_or_else(|| vec![test_thread()]))
        }

        async fn create_thread(&self, _: &std::path::Path) -> Result<HarnessThread> {
            Ok(test_thread())
        }

        async fn load_thread(
            &self,
            working_dir: &std::path::Path,
            thread_id: &str,
        ) -> Result<Vec<ThreadMessage>> {
            self.loaded_threads
                .lock()
                .unwrap()
                .push((working_dir.to_owned(), thread_id.to_owned()));
            Ok(vec![ThreadMessage {
                id: "saved-user-1".to_owned(),
                content: ThreadMessageContent::User {
                    text: "Saved prompt".to_owned(),
                },
            }])
        }

        async fn start(&self, request: RunRequest) -> Result<RunHandle> {
            self.started_threads.lock().unwrap().push(request.thread_id);
            self.started_working_dirs
                .lock()
                .unwrap()
                .push(request.working_dir);
            let (_, events) = mpsc::channel(1);
            let (approvals, _) = mpsc::channel(1);
            Ok(RunHandle::new(events, CancellationToken::new(), approvals))
        }
    }

    #[tokio::test]
    async fn prompts_append_to_the_selected_persistent_thread() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        app.conversation.input.insert_str("first prompt");
        app.send_prompt(&harness).await;
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-0".to_owned(),
            text: "first answer".to_owned(),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        app.conversation.input.insert_str("second prompt");
        app.send_prompt(&harness).await;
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
        app.screen = Screen::Conversation;
        app.conversation.input.insert_str("hello");

        app.send_prompt(&harness).await;

        assert_eq!(
            &*harness.started_working_dirs.lock().unwrap(),
            &[thread_working_dir]
        );
    }

    #[tokio::test]
    async fn thread_menu_is_the_default_and_opening_a_thread_loads_its_history() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir());
        assert_eq!(app.screen, Screen::Threads);
        app.refresh_threads(&harness).await;
        dispatch(&mut app, key(KeyCode::Up), &harness).await;
        assert_eq!(app.threads.selected, 0);
        app.threads.items.push(HarnessThread {
            id: "thread-2".to_owned(),
            ..test_thread()
        });
        dispatch(&mut app, key(KeyCode::Down), &harness).await;
        dispatch(&mut app, key(KeyCode::Down), &harness).await;
        assert_eq!(app.threads.selected, 1);
        dispatch(&mut app, key(KeyCode::Enter), &harness).await;

        assert_eq!(app.screen, Screen::Conversation);
        assert_eq!(
            app.conversation.current_thread.as_ref().unwrap().id,
            "thread-2"
        );
        assert_eq!(app.conversation.transcript.len(), 1);
        assert_eq!(
            app.conversation.transcript[0].primary_text(),
            "Saved prompt"
        );
    }

    #[tokio::test]
    async fn left_returns_to_threads_when_the_composer_is_empty() {
        let harness = TestHarness::default();
        let mut app = conversation_app();

        dispatch(&mut app, key(KeyCode::Left), &harness).await;

        assert_eq!(app.screen, Screen::Threads);
    }

    #[tokio::test]
    async fn left_stays_in_the_conversation_when_the_composer_has_text() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        app.conversation.input.insert_str("draft");

        dispatch(&mut app, key(KeyCode::Left), &harness).await;

        assert_eq!(app.screen, Screen::Conversation);
        assert_eq!(app.conversation.input.lines(), &["draft"]);
    }

    #[tokio::test]
    async fn mouse_wheel_scrolls_conversation_history() {
        let harness = TestHarness::default();
        let mut app = conversation_app();

        dispatch(&mut app, mouse_scroll(MouseEventKind::ScrollUp), &harness).await;
        assert_eq!(app.conversation.history_scroll, 3);

        dispatch(&mut app, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
        assert_eq!(app.conversation.history_scroll, 0);
    }

    #[tokio::test]
    async fn mouse_wheel_moves_thread_selection() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir());
        app.threads.items = (0..6)
            .map(|index| HarnessThread {
                id: format!("thread-{index}"),
                name: None,
                preview: String::new(),
                working_dir: Some(std::env::temp_dir()),
            })
            .collect();

        dispatch(&mut app, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
        assert_eq!(app.threads.selected, 3);

        dispatch(&mut app, mouse_scroll(MouseEventKind::ScrollUp), &harness).await;
        assert_eq!(app.threads.selected, 0);
    }

    #[tokio::test]
    async fn ctrl_t_toggles_full_activity_details_without_changing_the_prompt() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        app.conversation.input.insert_str("draft");
        let toggle = Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));

        dispatch(&mut app, toggle.clone(), &harness).await;
        assert!(app.conversation.full_activity_details);
        assert_eq!(app.conversation.input.lines(), &["draft"]);

        dispatch(&mut app, toggle, &harness).await;
        assert!(!app.conversation.full_activity_details);
        assert_eq!(app.conversation.input.lines(), &["draft"]);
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
        let mut app = App::new(std::env::temp_dir());
        app.refresh_threads(&harness).await;
        assert_eq!(app.threads.items[0].id, "first-1");
        assert_eq!(app.threads.items[1].id, "first-2");
        assert_eq!(app.threads.items[2].id, "second");

        dispatch(&mut app, key(KeyCode::Down), &harness).await;
        assert_eq!(app.threads.selected_thread().unwrap().id, "first-2");
        dispatch(&mut app, key(KeyCode::Down), &harness).await;
        assert_eq!(app.threads.selected_thread().unwrap().id, "second");
        dispatch(&mut app, key(KeyCode::Enter), &harness).await;
        assert_eq!(
            app.conversation.current_thread.as_ref().unwrap().id,
            "second"
        );
        assert_eq!(
            &*harness.loaded_threads.lock().unwrap(),
            &[(second_dir, "second".to_owned())]
        );
    }

    #[tokio::test]
    async fn creating_a_thread_opens_a_new_empty_conversation() {
        let mut app = App::new(std::env::temp_dir());
        let harness = TestHarness::default();
        dispatch(&mut app, key(KeyCode::Char('n')), &harness).await;

        assert_eq!(app.screen, Screen::Conversation);
        assert_eq!(
            app.conversation.current_thread.as_ref().unwrap().id,
            "thread-1"
        );
        assert!(app.conversation.transcript.is_empty());

        dispatch(&mut app, key(KeyCode::Char('n')), &harness).await;
        assert_eq!(app.conversation.input.lines(), &["n"]);
    }

    #[tokio::test]
    async fn escape_cancels_an_active_run_then_returns_to_threads_when_idle() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        let (_events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        app.conversation.active_run = Some(RunHandle::new(receiver, cancel.clone(), approvals));

        dispatch(&mut app, key(KeyCode::Esc), &harness).await;
        assert!(cancel.is_cancelled());
        assert_eq!(app.screen, Screen::Conversation);
        let status = app.conversation.status.as_ref().unwrap();
        assert_eq!(status.text, "Cancelling run");
        assert_eq!(status.kind, status::StatusKind::Info);

        app.apply_run_update(Some(RunEvent::Finished(RunOutcome::Cancelled)));
        dispatch(&mut app, key(KeyCode::Esc), &harness).await;
        assert_eq!(app.screen, Screen::Threads);
        assert_eq!(app.threads.items, vec![test_thread()]);

        dispatch(&mut app, key(KeyCode::Esc), &harness).await;
        assert_eq!(app.screen, Screen::Threads);
    }

    #[tokio::test]
    async fn approval_input_blocks_the_composer_and_sends_the_selected_decision() {
        let harness = TestHarness::default();
        let mut app = conversation_app();
        let (_events, receiver) = mpsc::channel(1);
        let (approvals, mut responses) = mpsc::channel(1);
        app.conversation.active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
        ));

        for (id, answer, decision) in [
            ("allow", 'y', ApprovalDecision::Allow),
            ("deny", 'n', ApprovalDecision::Deny),
        ] {
            app.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
                id: id.to_owned(),
                description: "cargo test".to_owned(),
            })));
            dispatch(&mut app, key(KeyCode::Enter), &harness).await;
            dispatch(&mut app, Event::Paste("ignored".to_owned()), &harness).await;
            dispatch(&mut app, key(KeyCode::PageUp), &harness).await;
            assert_eq!(app.conversation.history_scroll, 5);
            dispatch(&mut app, key(KeyCode::PageDown), &harness).await;
            assert_eq!(app.conversation.history_scroll, 0);
            assert_eq!(app.conversation.input.lines(), &[""]);
            assert_eq!(app.conversation.approvals.len(), 1);

            dispatch(&mut app, key(KeyCode::Char(answer)), &harness).await;
            let response = responses.try_recv().unwrap();
            assert_eq!(response.id, id);
            assert!(matches!(
                (response.decision, decision),
                (ApprovalDecision::Allow, ApprovalDecision::Allow)
                    | (ApprovalDecision::Deny, ApprovalDecision::Deny)
            ));
            assert!(app.conversation.approvals.is_empty());
            assert_eq!(app.screen, Screen::Conversation);
        }

        dispatch(&mut app, Event::Paste("next prompt".to_owned()), &harness).await;
        assert_eq!(app.conversation.input.lines(), &["next prompt"]);
        assert!(harness.started_threads.lock().unwrap().is_empty());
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
    fn run_status_appears_above_composer_and_errors_are_red() {
        use ratatui::style::Color;

        let mut app = conversation_app();
        app.apply_run_event(RunEvent::Status("Codex is working".to_owned()));
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();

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
            !app.conversation
                .transcript
                .iter()
                .any(|entry| entry.primary_text() == "Codex is working")
        );

        app.apply_run_event(RunEvent::Diagnostic("Codex failed".to_owned()));
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
        let status_text = (0..80)
            .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
            .collect::<String>();
        assert!(status_text.starts_with("Codex failed"));
        assert_eq!(terminal.backend().buffer()[(0, status_y)].fg, Color::Red);
    }

    #[test]
    fn failed_run_is_shown_as_a_red_status() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::Finished(RunOutcome::Failed(
            "Codex could not resume the thread".to_owned(),
        )));

        let status = app.conversation.status.as_ref().unwrap();
        assert_eq!(status.text, "Codex could not resume the thread");
        assert_eq!(status.kind, status::StatusKind::Error);
        assert!(app.conversation.transcript.is_empty());
    }

    #[tokio::test]
    async fn quit_is_global_and_shutdown_cancels_the_active_run() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir());
        let quit = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(
            app.handle_terminal_event(quit.clone(), &harness)
                .await
                .is_break()
        );
        dispatch(&mut app, Event::Paste("ignored".to_owned()), &harness).await;
        assert_eq!(app.conversation.input.lines(), &[""]);

        app.screen = Screen::Conversation;
        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        app.conversation.active_run = Some(RunHandle::new(receiver, cancel.clone(), approvals));
        let run_cancel = cancel.clone();
        let producer = tokio::spawn(async move {
            run_cancel.cancelled().await;
            events
                .send(RunEvent::Finished(RunOutcome::Cancelled))
                .await
                .unwrap();
        });

        assert!(app.handle_terminal_event(quit, &harness).await.is_break());
        app.shutdown().await;
        producer.await.unwrap();
        assert!(cancel.is_cancelled());
        assert!(app.conversation.active_run.is_none());
    }

    #[test]
    fn thread_screen_lists_threads_without_a_footer() {
        let mut app = App::new(std::env::temp_dir());
        app.threads.items.push(test_thread());
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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
        let mut app = App::new(std::env::temp_dir());
        app.threads.items = vec![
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
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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
    fn wrapped_thread_titles_indent_under_their_text() {
        let mut app = App::new(std::env::temp_dir());
        app.threads.items.push(HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("I traced Ghostty. named".to_owned()),
            preview: String::new(),
            working_dir: Some(std::path::PathBuf::from("x")),
        });
        let mut terminal = Terminal::new(TestBackend::new(13, 8)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
        let row_text = |row| {
            (0..13)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert_eq!(row_text(2), "  › I traced");
        assert_eq!(row_text(3), "    Ghostty.");
        assert_eq!(row_text(4), "    named");
    }

    #[test]
    fn wrapped_transcript_continuations_indent_under_the_marker() {
        let mut app = conversation_app();
        app.conversation.transcript.push(TranscriptEntry {
            id: "message-1".to_owned(),
            content: TranscriptContent::Assistant {
                text: "I traced Ghostty. named".to_owned(),
            },
        });
        let mut terminal = Terminal::new(TestBackend::new(13, 12)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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

        let mut app = conversation_app();
        app.conversation.transcript.push(TranscriptEntry {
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
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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

        let mut app = conversation_app();
        app.conversation.full_activity_details = true;
        app.conversation.transcript.push(TranscriptEntry {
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
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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
        let mut app = conversation_app();
        app.conversation.transcript.push(TranscriptEntry {
            id: "file-change-1".to_owned(),
            content: TranscriptContent::Activity(activity()),
        });
        let mut terminal = Terminal::new(TestBackend::new(50, 14)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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

        app.conversation.full_activity_details = true;
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
        assert!(text(&terminal).contains("@@ -1 +1 @@"));
        assert!(text(&terminal).contains("+new"));
    }

    #[test]
    fn mcp_calls_are_rendered_as_mcp_activities() {
        let mut app = conversation_app();
        app.conversation.transcript.push(TranscriptEntry {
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
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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

        let mut app = App::new(std::env::temp_dir());
        app.threads.status = Some(status::StatusMessage::error("Could not load threads"));
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();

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
        let mut app = conversation_app();
        let thread_working_dir = std::path::PathBuf::from("workspace/thread");
        app.conversation
            .current_thread
            .as_mut()
            .unwrap()
            .working_dir = Some(thread_working_dir.clone());
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();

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

        let thread = app.conversation.current_thread.as_mut().unwrap();
        thread.name = None;
        thread.preview.clear();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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

    #[test]
    fn renders_small_terminals_and_approval_details_without_a_real_terminal() {
        let mut app = conversation_app();
        app.apply_run_event(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval-1".to_owned(),
            description: "cargo test".to_owned(),
        }));
        for (width, height) in [(1, 1), (20, 8), (100, 28)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| crate::tui::draw(frame, &app))
                .unwrap();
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
        let mut app = conversation_app();
        app.conversation.input.insert_str("plain prompt");
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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
            &mut app,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            &harness,
        )
        .await;
        assert_eq!(app.conversation.input.lines(), &["plain prompt", ""]);
        assert!(harness.started_threads.lock().unwrap().is_empty());

        dispatch(&mut app, key(KeyCode::Enter), &harness).await;
        assert_eq!(app.conversation.input.lines(), &[""]);
        assert_eq!(
            app.conversation.transcript[0].primary_text(),
            "plain prompt"
        );
        assert_eq!(&*harness.started_threads.lock().unwrap(), &["thread-1"]);
    }

    #[test]
    fn idle_composer_has_no_placeholder_or_footer() {
        let app = conversation_app();
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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
        let mut app = conversation_app();
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();

        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        app.conversation.active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
        ));
        drop(events);

        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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

        let mut app = conversation_app();
        app.conversation.transcript = vec![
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
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();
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
}
