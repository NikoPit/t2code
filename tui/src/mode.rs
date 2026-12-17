//! Which surface owns the keyboard.
//!
//! Every input event is routed by [`Tui::mode`], so "who sees this key" is answered by one
//! function instead of by a guard at the top of every handler.

use crossterm::event::{KeyCode, KeyEvent};

use crate::{Screen, Tui};

/// The surface that owns the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The first thread listing is in flight and nothing else can be done.
    Loading,
    /// The thread menu.
    Menu,
    /// The thread search field, which takes the letters the menu would use.
    MenuSearch,
    /// The model picker, on either of its pages.
    Picker,
    /// The permission mode picker.
    PermissionPicker,
    /// The question asked before a thread is archived.
    ArchiveConfirm,
    /// The conversation screen, with the composer focused.
    Conversation,
    /// The approval prompt.
    Approval,
    /// The elicitation form.
    Elicitation,
    /// The context usage popup.
    ContextUsage,
    /// The hint that a second Ctrl+C quits, shown for a moment after the first one.
    QuitConfirm,
}

impl Tui {
    /// The surface that owns the keyboard right now.
    ///
    /// The order is the priority: a popup claims input before the screen underneath it, and a
    /// pending quit confirmation claims Ctrl+C before the screen does.
    pub(crate) fn mode(&self) -> Mode {
        if self.threads.models.is_open() {
            return Mode::Picker;
        }
        if self.threads.pending_archive.is_some() {
            return Mode::ArchiveConfirm;
        }
        if self.quit_deadline.is_some() {
            return Mode::QuitConfirm;
        }
        match self.screen {
            Screen::Loading => Mode::Loading,
            Screen::Threads if self.threads.is_searching() => Mode::MenuSearch,
            Screen::Threads => Mode::Menu,
            Screen::Conversation => self.conversation_mode(),
        }
    }

    fn conversation_mode(&self) -> Mode {
        if self.conversation.permissions.is_open() {
            return Mode::PermissionPicker;
        }
        let session = self.app.conversation().focused_session();
        if session.is_some_and(|session| !session.approvals.is_empty()) {
            return Mode::Approval;
        }
        if session.is_some_and(|session| !session.elicitations.is_empty()) {
            return Mode::Elicitation;
        }
        if self.conversation.context_open {
            return Mode::ContextUsage;
        }
        Mode::Conversation
    }

    /// Whether a held key keeps acting here.
    ///
    /// Everything else waits for a new press, so a held Enter cannot open a second thread or
    /// answer a prompt twice.
    pub(crate) fn allows_repeat(&self, key: KeyEvent) -> bool {
        match self.mode() {
            Mode::MenuSearch => true,
            Mode::Menu => {
                matches!(key.code, KeyCode::Enter | KeyCode::Right)
                    || (key.code == KeyCode::Char('l') && key.modifiers.is_empty())
            }
            Mode::Picker => self.threads.models.accepts_repeat(key),
            Mode::PermissionPicker => self.conversation.permissions.accepts_repeat(key),
            _ => false,
        }
    }
}
