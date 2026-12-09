use super::{Screen, Tui};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use t2code_app::conversation::{TranscriptContent, TranscriptEntry};
use t2code_harness::{AgentActivityKind, HarnessSet, RunEvent, test_support::test_thread};

pub(super) fn primary_text(entry: &TranscriptEntry) -> &str {
    match &entry.content {
        TranscriptContent::User { text, .. }
        | TranscriptContent::Assistant { text }
        | TranscriptContent::System { text } => text,
        TranscriptContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution { command, .. } => command,
            AgentActivityKind::FileChange { change } => &change.path,
            AgentActivityKind::ToolCall { name, .. } => name,
            AgentActivityKind::McpCall { tool, .. } => tool,
        },
    }
}

pub(super) fn conversation_ui() -> Tui {
    let mut ui = Tui::new(std::env::temp_dir(), "Test", t2code_app::Config::default());
    ui.app.apply_thread_refresh_result(Ok(vec![test_thread()]));
    ui.app.open_loaded_thread(test_thread(), Vec::new());
    ui.screen = Screen::Conversation;
    ui
}

pub(super) fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::empty()))
}

pub(super) fn mouse_scroll(kind: MouseEventKind) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::empty(),
    })
}

pub(super) async fn dispatch(ui: &mut Tui, event: Event, harnesses: &(impl HarnessSet + ?Sized)) {
    assert!(
        ui.handle_terminal_event(event, harnesses)
            .await
            .is_continue()
    );
}

pub(super) fn apply_run_event(ui: &mut Tui, event: RunEvent) {
    ui.apply_run_update(Some(event));
}
