mod conversation;
mod markdown;
mod status;
mod threads;
mod wrapping;

#[cfg(test)]
mod tests;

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

use crate::app::App;
use crate::harness::{Harness, RunEvent};
use conversation::ConversationView;
use threads::ThreadListView;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Threads,
    Conversation,
}

struct Tui {
    app: App,
    screen: Screen,
    threads: ThreadListView,
    conversation: ConversationView,
}

impl Tui {
    fn new(working_dir: PathBuf) -> Self {
        Self {
            app: App::new(working_dir),
            screen: Screen::Threads,
            threads: ThreadListView::default(),
            conversation: ConversationView::default(),
        }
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

    fn apply_run_update(&mut self, event: Option<RunEvent>) {
        if matches!(
            &event,
            Some(
                RunEvent::AssistantTextDelta { .. }
                    | RunEvent::AssistantMessage { .. }
                    | RunEvent::Activity { .. }
                    | RunEvent::ApprovalRequired(_)
            )
        ) {
            self.conversation.history_scroll = 0;
        }
        self.app.apply_run_update(event);
    }
}

fn draw(frame: &mut ratatui::Frame<'_>, ui: &Tui) {
    match ui.screen {
        Screen::Threads => ui.threads.draw(frame, &ui.app.threads),
        Screen::Conversation => {
            ui.conversation
                .draw(frame, &ui.app.conversation, &ui.app.working_dir)
        }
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
    let mut ui = Tui::new(working_dir);
    terminal.draw(|frame| draw(frame, &ui))?;
    ui.app.initialize(&harness).await;
    let mut input_events = EventStream::new();

    let result = async {
        loop {
            terminal.draw(|frame| draw(frame, &ui))?;

            let event = tokio::select! {
                input = input_events.next() => RuntimeInput::Terminal(input),
                event = ui.app.next_run_event() => RuntimeInput::RunUpdate(event),
            };

            match event {
                RuntimeInput::RunUpdate(event) => ui.apply_run_update(event),
                RuntimeInput::Terminal(Some(Ok(event))) => {
                    if ui.handle_terminal_event(event, &harness).await.is_break() {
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

    ui.app.shutdown().await;
    result
}
