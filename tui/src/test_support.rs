use super::{Screen, Tui};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use t2code_app::conversation::{TranscriptContent, TranscriptEntry};
use t2code_harness::{AgentActivityKind, Harness, RunEvent, test_support::test_thread};

pub(super) fn primary_text(entry: &TranscriptEntry) -> &str {
    match &entry.content {
        TranscriptContent::User { text } | TranscriptContent::System { text } => text,
        TranscriptContent::Assistant { blocks } => blocks
            .iter()
            .find_map(|block| match block {
                t2code_harness::AssistantContentBlock::Markdown(text) => Some(text.as_str()),
                t2code_harness::AssistantContentBlock::Image { .. } => None,
            })
            .unwrap_or_default(),
        TranscriptContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution { command, .. } => command,
            AgentActivityKind::FileChange { change } => &change.path,
            AgentActivityKind::ToolCall { name, .. } => name,
            AgentActivityKind::McpCall { tool, .. } => tool,
            AgentActivityKind::Image { source } => match source {
                t2code_harness::ImageSource::Path(path) => path,
                t2code_harness::ImageSource::Base64(_)
                | t2code_harness::ImageSource::Unavailable => "image",
            },
        },
    }
}

pub(super) fn conversation_ui() -> Tui {
    let mut ui = Tui::new(std::env::temp_dir(), "Test");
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

pub(super) async fn dispatch(ui: &mut Tui, event: Event, harness: &impl Harness) {
    assert!(ui.handle_terminal_event(event, harness).await.is_continue());
}

pub(super) fn apply_run_event(ui: &mut Tui, event: RunEvent) {
    ui.apply_run_update(Some(event));
}
