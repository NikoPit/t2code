use std::{collections::VecDeque, path::PathBuf};

use anyhow::Result;
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use tui_textarea::TextArea;

use crate::harness::{
    ApprovalDecision, ApprovalRequest, Harness, RunEvent, RunHandle, RunOutcome, RunRequest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    User,
    Assistant,
    Tool,
    System,
}

#[derive(Debug, Clone)]
pub(crate) struct TranscriptEntry {
    pub id: String,
    pub kind: EntryKind,
    pub text: String,
}

pub(crate) struct App {
    pub working_dir: PathBuf,
    pub transcript: Vec<TranscriptEntry>,
    pub input: TextArea<'static>,
    pub active_run: Option<RunHandle>,
    pub status: Option<String>,
    pub history_scroll: u16,
    pub approvals: VecDeque<ApprovalRequest>,
}

impl App {
    fn new(working_dir: PathBuf) -> Self {
        Self {
            working_dir,
            transcript: Vec::new(),
            input: prompt_editor(),
            active_run: None,
            status: None,
            history_scroll: 0,
            approvals: VecDeque::new(),
        }
    }

    fn push_entry(&mut self, id: String, kind: EntryKind, text: String) {
        if let Some(entry) = self.transcript.iter_mut().find(|entry| entry.id == id) {
            entry.text = text;
        } else {
            self.transcript.push(TranscriptEntry { id, kind, text });
        }
        self.history_scroll = 0;
    }

    fn append_assistant_delta(&mut self, item_id: String, delta: String) {
        if let Some(entry) = self.transcript.iter_mut().find(|entry| entry.id == item_id) {
            entry.text.push_str(&delta);
        } else {
            self.transcript.push(TranscriptEntry {
                id: item_id,
                kind: EntryKind::Assistant,
                text: delta,
            });
        }
        self.history_scroll = 0;
    }

    fn apply_run_event(&mut self, event: RunEvent) {
        match event {
            RunEvent::Status(status) => self.status = Some(status),
            RunEvent::AssistantTextDelta { item_id, delta } => {
                self.append_assistant_delta(item_id, delta);
            }
            RunEvent::AssistantMessage { item_id, text } => {
                self.push_entry(item_id, EntryKind::Assistant, text);
            }
            RunEvent::ToolActivity {
                item_id,
                description,
                completed,
            } => {
                let text = if completed {
                    format!("Finished: {description}")
                } else {
                    format!("Running: {description}")
                };
                self.push_entry(item_id, EntryKind::Tool, text);
            }
            RunEvent::Diagnostic(message) => {
                self.status = None;
                self.transcript.push(TranscriptEntry {
                    id: format!("diagnostic-{}", self.transcript.len()),
                    kind: EntryKind::System,
                    text: message,
                });
            }
            RunEvent::ApprovalRequired(request) => {
                self.status = None;
                self.push_entry(
                    format!("approval-{}", request.id),
                    EntryKind::System,
                    format!("Approval requested:\n{}", request.description),
                );
                self.approvals.push_back(request);
            }
            RunEvent::ApprovalResolved { id } => {
                self.approvals.retain(|request| request.id != id);
            }
            RunEvent::Finished(outcome) => {
                self.status = None;
                let message = match outcome {
                    RunOutcome::Succeeded => None,
                    RunOutcome::Failed(message) => Some(message),
                    RunOutcome::Cancelled => Some("Cancelled".to_owned()),
                };
                if let Some(message) = message {
                    self.transcript.push(TranscriptEntry {
                        id: "run-error".to_owned(),
                        kind: EntryKind::System,
                        text: message,
                    });
                }
                self.active_run = None;
                self.approvals.clear();
            }
        }
    }

    async fn send_prompt(&mut self, harness: &impl Harness) {
        if self.active_run.is_some() {
            return;
        }

        let prompt = self.input.lines().join("\n").trim().to_owned();
        if prompt.is_empty() {
            return;
        }

        self.transcript.clear();
        self.approvals.clear();
        self.transcript.push(TranscriptEntry {
            id: "user".to_owned(),
            kind: EntryKind::User,
            text: prompt.clone(),
        });
        self.input = prompt_editor();
        self.history_scroll = 0;
        self.status = Some(format!("Starting {}", harness.id()));

        match harness
            .start(RunRequest {
                working_dir: self.working_dir.clone(),
                prompt,
            })
            .await
        {
            Ok(run) => self.active_run = Some(run),
            Err(error) => {
                self.status = None;
                self.transcript.push(TranscriptEntry {
                    id: format!("error-{}", self.transcript.len()),
                    kind: EntryKind::System,
                    text: error.to_string(),
                });
            }
        }
    }
}

enum RuntimeInput {
    Terminal(Option<std::result::Result<Event, std::io::Error>>),
    RunUpdate(Option<RunEvent>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptAction {
    Submit,
    Newline,
}

fn prompt_action(key: crossterm::event::KeyEvent) -> Option<PromptAction> {
    if key.code != KeyCode::Enter {
        return None;
    }
    Some(if key.modifiers.contains(KeyModifiers::SHIFT) {
        PromptAction::Newline
    } else {
        PromptAction::Submit
    })
}

pub async fn run(working_dir: PathBuf, harness: impl Harness) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = async {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        run_terminal(&mut terminal, working_dir, harness).await
    }
    .await;
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

async fn run_terminal(
    terminal: &mut DefaultTerminal,
    working_dir: PathBuf,
    harness: impl Harness,
) -> Result<()> {
    let mut app = App::new(working_dir);
    let mut input_events = EventStream::new();

    loop {
        terminal.draw(|frame| crate::tui::draw(frame, &app))?;

        let event = if let Some(run) = app.active_run.as_mut() {
            tokio::select! {
                input = input_events.next() => RuntimeInput::Terminal(input),
                event = run.next_event() => RuntimeInput::RunUpdate(event),
            }
        } else {
            RuntimeInput::Terminal(input_events.next().await)
        };

        match event {
            RuntimeInput::RunUpdate(Some(event)) => app.apply_run_event(event),
            RuntimeInput::RunUpdate(None) => {
                app.active_run = None;
                app.approvals.clear();
                app.status = None;
                app.transcript.push(TranscriptEntry {
                    id: "disconnected".to_owned(),
                    kind: EntryKind::System,
                    text: "Agent disconnected without reporting a result".to_owned(),
                });
            }
            RuntimeInput::Terminal(Some(Ok(Event::Key(key))))
                if key.kind == KeyEventKind::Press =>
            {
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    if let Some(run) = &app.active_run {
                        run.cancel();
                    }
                    break;
                }

                if key.code == KeyCode::Esc {
                    if let Some(run) = &app.active_run {
                        run.cancel();
                        app.status = Some("Cancelling run".to_owned());
                    }
                    continue;
                }

                if let Some(approval) = app.approvals.front() {
                    if key.code == KeyCode::PageUp {
                        app.history_scroll = app.history_scroll.saturating_add(5);
                        continue;
                    }
                    if key.code == KeyCode::PageDown {
                        app.history_scroll = app.history_scroll.saturating_sub(5);
                        continue;
                    }
                    let decision = match key.code {
                        KeyCode::Char('y' | 'Y') => Some(ApprovalDecision::Allow),
                        KeyCode::Char('n' | 'N') => Some(ApprovalDecision::Deny),
                        _ => None,
                    };
                    if let (Some(decision), Some(run)) = (decision, app.active_run.as_ref()) {
                        match run.respond(approval.id.clone(), decision).await {
                            Ok(()) => {
                                app.approvals.pop_front();
                                app.status = Some("Approval response sent".to_owned());
                            }
                            Err(error) => {
                                app.transcript.push(TranscriptEntry {
                                    id: "approval-error".to_owned(),
                                    kind: EntryKind::System,
                                    text: error.to_string(),
                                });
                            }
                        }
                    }
                    continue;
                }

                if let Some(action) = prompt_action(key) {
                    match action {
                        PromptAction::Newline => app.input.insert_newline(),
                        PromptAction::Submit => app.send_prompt(&harness).await,
                    }
                    continue;
                }

                match key.code {
                    KeyCode::PageUp => {
                        app.history_scroll = app.history_scroll.saturating_add(5);
                    }
                    KeyCode::PageDown => {
                        app.history_scroll = app.history_scroll.saturating_sub(5);
                    }
                    _ => {
                        app.input.input(key);
                    }
                }
            }
            RuntimeInput::Terminal(Some(Ok(Event::Resize(_, _)))) => {}
            RuntimeInput::Terminal(Some(Ok(Event::Paste(text)))) if app.approvals.is_empty() => {
                app.input.insert_str(text);
            }
            RuntimeInput::Terminal(Some(Ok(_))) => {}
            RuntimeInput::Terminal(Some(Err(error))) => return Err(error.into()),
            RuntimeInput::Terminal(None) => {
                return Err(anyhow::anyhow!("terminal input stream closed"));
            }
        }
    }

    if let Some(mut run) = app.active_run.take() {
        run.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while run.next_event().await.is_some() {}
        })
        .await;
    }

    Ok(())
}

fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_cursor_line_style(ratatui::style::Style::default());
    input.set_placeholder_text("Ask Codex to do anything");
    input.set_block(ratatui::widgets::Block::default());
    input
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ratatui::{Terminal, backend::TestBackend, style::Modifier};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    struct TestHarness;

    #[async_trait]
    impl Harness for TestHarness {
        fn id(&self) -> &'static str {
            "test"
        }
        async fn start(&self, _: RunRequest) -> Result<RunHandle> {
            let (_, events) = mpsc::channel(1);
            let (approvals, _) = mpsc::channel(1);
            Ok(RunHandle::new(events, CancellationToken::new(), approvals))
        }
    }

    #[tokio::test]
    async fn fresh_runs_do_not_reuse_the_previous_output() {
        let mut app = App::new(std::env::temp_dir());
        app.input.insert_str("first prompt");
        app.send_prompt(&TestHarness).await;
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-0".to_owned(),
            text: "first answer".to_owned(),
        });
        app.apply_run_event(RunEvent::Finished(RunOutcome::Succeeded));
        app.input.insert_str("second prompt");
        app.send_prompt(&TestHarness).await;
        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-0".to_owned(),
            text: "second answer".to_owned(),
        });
        assert_eq!(app.transcript.len(), 2);
        assert_eq!(app.transcript[0].text, "second prompt");
        assert_eq!(app.transcript[1].text, "second answer");
    }

    #[test]
    fn assistant_deltas_append_and_final_message_replaces_the_streamed_text() {
        let mut app = App::new(std::env::temp_dir());
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "item-1".to_owned(),
            delta: "partial".to_owned(),
        });
        app.apply_run_event(RunEvent::AssistantTextDelta {
            item_id: "item-1".to_owned(),
            delta: " response".to_owned(),
        });
        assert_eq!(app.transcript[0].text, "partial response");

        app.apply_run_event(RunEvent::AssistantMessage {
            item_id: "item-1".to_owned(),
            text: "complete response".to_owned(),
        });
        assert_eq!(app.transcript.len(), 1);
        assert_eq!(app.transcript[0].text, "complete response");
    }

    #[test]
    fn renders_small_terminals_and_approval_details_without_a_real_terminal() {
        let mut app = App::new(std::env::temp_dir());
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

    #[test]
    fn prompt_is_not_underlined_and_enter_keys_have_the_requested_actions() {
        let mut app = App::new(std::env::temp_dir());
        app.input.insert_str("plain prompt");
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

        assert_eq!(
            prompt_action(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::empty()
            )),
            Some(PromptAction::Submit)
        );
        assert_eq!(
            prompt_action(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::SHIFT
            )),
            Some(PromptAction::Newline)
        );
    }

    #[test]
    fn idle_composer_shows_its_prompt_and_only_supported_control_hints() {
        let app = App::new(std::env::temp_dir());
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

        assert!(text.contains("Ask Codex to do anything"));
        assert!(text.contains("enter send"));
        assert!(text.contains("shift+enter newline"));
        assert!(text.contains("ctrl+c quit"));
        assert!(!text.contains("Tab"));
        assert!(!text.contains("queue"));
        assert!(!text.contains("shortcuts"));
    }

    #[test]
    fn active_run_footer_replaces_idle_hints_without_stale_text() {
        let mut app = App::new(std::env::temp_dir());
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| crate::tui::draw(frame, &app))
            .unwrap();

        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        app.active_run = Some(RunHandle::new(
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

        assert!(text.contains("esc interrupt"));
        assert!(text.contains("ctrl+c quit"));
        assert!(!text.contains("shift+enter"));
        assert!(!text.contains("newline"));
    }

    #[test]
    fn transcript_uses_codex_prompt_and_output_markers() {
        let mut app = App::new(std::env::temp_dir());
        app.transcript = vec![
            TranscriptEntry {
                id: "user".to_owned(),
                kind: EntryKind::User,
                text: "inspect the project".to_owned(),
            },
            TranscriptEntry {
                id: "assistant".to_owned(),
                kind: EntryKind::Assistant,
                text: "I will inspect it.".to_owned(),
            },
        ];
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

        assert!(text.contains("› inspect the project"));
        assert!(text.contains("• I will inspect it."));
        assert!(!text.contains("you:"));
        assert!(!text.contains("agent:"));
    }
}
