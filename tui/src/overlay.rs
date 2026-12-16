//! Popups that sit above the current screen.
//!
//! One stack decides which popup is in front and which popup sees an event first. Input walks
//! it top-down and drawing walks it bottom-up, so the popup that owns a key is always the one
//! drawn on top.

use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{Frame, layout::Rect};
use t2code_app::App;
use tokio::time::Instant;

use crate::{
    Screen, Tui,
    conversation::{ApprovalOverlay, ContextPopupOverlay, ConversationView, ElicitationOverlay},
    effects::Effect,
    is_copy_key,
    keys::{self, Binding, Key},
    threads::{self, ThreadListView},
    toast,
};

/// How long the quit confirmation waits for the second Ctrl+C.
const QUIT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(2);

/// What a popup did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The popup left the event alone. The popup below it, then the screen, sees it.
    Ignored,
    /// The popup handled the event. Nothing below it sees it.
    Consumed,
    /// The popup handled the event and asked to leave the app.
    Close,
}

/// The state a popup reads and changes.
pub(crate) struct OverlayContext<'a> {
    /// The screen the stack is drawn above.
    pub(crate) screen: Screen,
    pub(crate) app: &'a mut App,
    pub(crate) threads: &'a mut ThreadListView,
    pub(crate) conversation: &'a mut ConversationView,
    /// Set while the quit confirmation waits for a second Ctrl+C.
    pub(crate) quit_deadline: &'a mut Option<Instant>,
    /// Effects the popup asks the event loop to perform.
    pub(crate) effects: Vec<Effect>,
}

/// A popup drawn above the current screen.
///
/// [`Tui::overlays`] lists the open popups bottom-most first, and it is the only place that
/// decides the priority between them. Entries carry no state of their own: what they show and
/// change lives in the UI and reaches them through [`OverlayContext`].
pub(crate) trait Overlay {
    /// Applies `event` and reports how far it should travel.
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome;

    /// Draws the popup inside `area`, which is the area of the screen below it.
    ///
    /// Popups whose height drives a layout, such as approvals and elicitations, are drawn by
    /// that layout instead and leave this empty.
    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, ctx: &mut OverlayContext<'_>) {
        let _ = (frame, area, ctx);
    }
}

/// The hint that a second Ctrl+C quits.
///
/// It is only on the stack while [`Tui::quit_deadline`] is set, so it claims Ctrl+C only then.
pub(crate) struct QuitConfirmation;

/// What a key asks of the quit confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitIntent {
    /// Confirms the quit, or opens the confirmation when its window already ran out.
    Confirm,
}

/// The state a quit confirmation binding depends on.
struct QuitContext {
    /// The transcript selection holds text, so the copy shortcut belongs to the copy.
    copyable: bool,
}

fn without_selection(context: &QuitContext) -> bool {
    !context.copyable
}

/// The quit confirmation's keys, in priority order.
///
/// Only Ctrl+C confirms it: Cmd+C keeps copying, and repeating the key confirms nothing.
const QUIT_BINDINGS: &[Binding<QuitIntent, QuitContext>] = &[
    Binding::new(
        Key::Exact(KeyCode::Char('c'), KeyModifiers::CONTROL),
        QuitIntent::Confirm,
    )
    .when(without_selection),
    Binding::new(
        Key::Exact(KeyCode::Char('C'), KeyModifiers::CONTROL),
        QuitIntent::Confirm,
    )
    .when(without_selection),
];

impl Overlay for QuitConfirmation {
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome {
        let Event::Key(key) = event else {
            return Outcome::Ignored;
        };
        let context = QuitContext {
            // Copying a selection outranks quitting, with or without the hint.
            copyable: ctx.screen == Screen::Conversation
                && ctx.conversation.selection.text().is_some(),
        };
        if keys::resolve(QUIT_BINDINGS, *key, &context).is_none() {
            return Outcome::Ignored;
        }
        if ctx
            .quit_deadline
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            *ctx.quit_deadline = None;
            return Outcome::Close;
        }
        // The window ran out before the loop cleared the deadline.
        *ctx.quit_deadline = Some(Instant::now() + QUIT_CONFIRMATION_TIMEOUT);
        Outcome::Consumed
    }

    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, _ctx: &mut OverlayContext<'_>) {
        toast::draw_box(
            frame,
            area,
            area.y,
            toast::ToastKind::Warning,
            "Press Ctrl+C again to quit",
        );
    }
}

impl Tui {
    /// The popups above the current screen, bottom-most first.
    ///
    /// From the bottom: the quit hint, the context usage popup, an elicitation, an approval,
    /// the archive confirmation and the model picker. Each entry wins an event against every
    /// entry before it, so the list is the priority order, and a popup that is not listed
    /// here neither sees events nor draws.
    pub(crate) fn overlays(&self) -> Vec<Box<dyn Overlay>> {
        let mut overlays: Vec<Box<dyn Overlay>> = Vec::new();
        if self.quit_deadline.is_some() {
            overlays.push(Box::new(QuitConfirmation));
        }
        if self.screen == Screen::Conversation {
            if self.conversation.context_open {
                overlays.push(Box::new(ContextPopupOverlay));
            }
            if let Some(session) = self.app.conversation().focused_session() {
                // An approval takes the composer's rows while both wait, so it is in front.
                if !session.elicitations.is_empty() {
                    overlays.push(Box::new(ElicitationOverlay));
                }
                if !session.approvals.is_empty() {
                    overlays.push(Box::new(ApprovalOverlay));
                }
            }
        }
        if self.screen == Screen::Threads && self.threads.pending_archive.is_some() {
            overlays.push(Box::new(threads::ArchiveOverlay));
        }
        if self.threads.models.is_open() {
            overlays.push(Box::new(threads::models::ModelPickerOverlay));
        }
        overlays
    }

    /// Walks the popup stack top-down and returns the effects of the first popup that took
    /// `event`, or `None` when every popup ignored it. [`Outcome::Close`] adds the quit effect
    /// on the way out.
    pub(crate) fn handle_overlay_event(&mut self, event: &Event) -> Option<Vec<Effect>> {
        let overlays = self.overlays();
        if overlays.is_empty() {
            return None;
        }
        let mut ctx = OverlayContext {
            screen: self.screen,
            app: &mut self.app,
            threads: &mut self.threads,
            conversation: &mut self.conversation,
            quit_deadline: &mut self.quit_deadline,
            effects: Vec::new(),
        };
        for mut overlay in overlays.into_iter().rev() {
            match overlay.handle(event, &mut ctx) {
                Outcome::Ignored => {}
                Outcome::Consumed => return Some(ctx.effects),
                Outcome::Close => {
                    ctx.effects.push(Effect::Quit);
                    return Some(ctx.effects);
                }
            }
        }
        None
    }

    /// Draws the popup stack bottom-up, the reverse of the order input walks it.
    pub(crate) fn draw_overlays(&mut self, frame: &mut Frame<'_>) {
        for mut overlay in self.overlays() {
            let mut ctx = OverlayContext {
                screen: self.screen,
                app: &mut self.app,
                threads: &mut self.threads,
                conversation: &mut self.conversation,
                quit_deadline: &mut self.quit_deadline,
                effects: Vec::new(),
            };
            overlay.draw(frame, frame.area(), &mut ctx);
        }
    }

    /// Drops the quit confirmation unless the event is the Ctrl+C that confirms it.
    pub(crate) fn reset_quit_on_input(&mut self, event: &Event) {
        match event {
            Event::Key(key)
                if key.kind != KeyEventKind::Release
                    && !(is_copy_key(key.code, key.modifiers)
                        && key.modifiers == KeyModifiers::CONTROL) =>
            {
                self.quit_deadline = None;
            }
            Event::Paste(_) => self.quit_deadline = None,
            _ => {}
        }
    }

    /// Opens the quit confirmation, so the next Ctrl+C within the window quits.
    pub(crate) fn arm_quit(&mut self) {
        self.quit_deadline = Some(Instant::now() + QUIT_CONFIRMATION_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn the_quit_confirmation_claims_one_ctrl_c_per_press() {
        let free = QuitContext { copyable: false };
        let copying = QuitContext { copyable: true };
        let resolve =
            |key: KeyEvent, context: &QuitContext| keys::resolve(QUIT_BINDINGS, key, context);
        let press = |modifiers| KeyEvent::new(KeyCode::Char('c'), modifiers);

        assert_eq!(
            resolve(press(KeyModifiers::CONTROL), &free),
            Some(QuitIntent::Confirm)
        );
        // A transcript selection keeps the copy shortcut for copying.
        assert_eq!(resolve(press(KeyModifiers::CONTROL), &copying), None);
        // Cmd+C never confirms a quit.
        assert_eq!(resolve(press(KeyModifiers::SUPER), &free), None);
        // Holding the key does not confirm it either.
        let repeat = KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Repeat,
        );
        assert_eq!(resolve(repeat, &free), None);
        // Nothing else is the confirmation's.
        assert_eq!(
            resolve(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &free),
            None
        );
    }
}
