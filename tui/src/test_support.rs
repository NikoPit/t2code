use super::{
    HarnessDescriptor, Screen, Tui,
    effects::{self, InputContext},
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui_image::{picker::Picker, protocol::Protocol};
use t2code_app::{
    conversation::{TranscriptContent, TranscriptEntry},
    threads::HarnessThreadListResult,
};
use t2code_harness::{
    AgentActivityKind, HarnessId, HarnessSet, HarnessThread, PromptImage, RunEvent,
    test_support::test_thread,
};

pub(super) fn test_harnesses() -> Vec<HarnessDescriptor> {
    vec![HarnessDescriptor::new("test", "Test")]
}

pub(super) fn test_refresh_results(
    result: anyhow::Result<Vec<HarnessThread>>,
) -> Vec<HarnessThreadListResult> {
    vec![HarnessThreadListResult {
        harness_id: HarnessId::from("test"),
        display_name: "Test".to_owned(),
        result,
    }]
}

pub(super) fn primary_text(entry: &TranscriptEntry) -> &str {
    match &entry.content {
        TranscriptContent::User { text, .. }
        | TranscriptContent::Assistant { text }
        | TranscriptContent::System { text }
        | TranscriptContent::Error { text } => text,
        TranscriptContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution { command, .. } => command,
            AgentActivityKind::FileChange { change } => &change.path,
            AgentActivityKind::Search { name, .. }
            | AgentActivityKind::Read { name, .. }
            | AgentActivityKind::Fetch { name, .. }
            | AgentActivityKind::ToolCall { name, .. } => name,
            AgentActivityKind::McpCall { tool, .. } => tool,
            AgentActivityKind::Thinking { text } => text,
            AgentActivityKind::ContextCompaction { .. } => "Compacted",
        },
    }
}

pub(super) fn conversation_ui() -> Tui {
    let mut ui = Tui::new(
        std::env::temp_dir(),
        test_harnesses(),
        t2code_app::Config::default(),
    );
    ui.app
        .apply_thread_refresh_results(test_refresh_results(Ok(vec![test_thread()])));
    ui.app
        .open_loaded_thread(test_thread(), t2code_harness::LoadedThread::default());
    ui.clipboard_image_loader = no_clipboard_image;
    ui.screen = Screen::Conversation;
    ui
}

fn no_clipboard_image(
    _picker: Option<Picker>,
) -> std::result::Result<(PromptImage, Option<Protocol>), String> {
    Err("test clipboard has no image".to_owned())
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

/// Handles `event` and performs the effects it asks for, as the event loop does.
pub(super) async fn dispatch(ui: &mut Tui, event: Event, harnesses: &(impl HarnessSet + ?Sized)) {
    assert!(
        !dispatch_quit(ui, event, harnesses).await,
        "unexpected quit"
    );
}

/// Handles `event`, performs its effects and returns whether it asked the app to quit.
pub(super) async fn dispatch_quit(
    ui: &mut Tui,
    event: Event,
    harnesses: &(impl HarnessSet + ?Sized),
) -> bool {
    let effects = ui.handle_terminal_event(event, &InputContext::default());
    effects::perform_all(ui, effects, harnesses).await
}

pub(super) fn apply_run_event(ui: &mut Tui, event: RunEvent) {
    ui.apply_run_update(Some(event));
}
