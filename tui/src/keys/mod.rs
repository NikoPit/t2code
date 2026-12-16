//! Key bindings as data.
//!
//! Each surface declares one table of [`Binding`]s and asks [`resolve`] what a key event means
//! there, instead of deciding it with a `match` that has to be kept in step with a second
//! hand-written keymap. Priority is the table order: the first binding that matches a key and
//! whose condition holds wins, so a table reads top-down as the priority list.
//!
//! The key kind is decided here as well. A table never sees a [`KeyEventKind::Release`], and a
//! [`KeyEventKind::Repeat`] only reaches the bindings that opted into repeats with
//! [`Binding::repeat`].

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// What a binding matches.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Key {
    /// `code` with exactly `modifiers` held.
    Exact(KeyCode, KeyModifiers),
    /// `code` whatever modifiers are held, for keys whose handler does not look at them.
    AnyModifiers(KeyCode),
    /// A character typed into a text field. Terminals report the character itself and keep
    /// SHIFT held for shifted ones, so nothing but SHIFT may be held.
    Character,
    /// Whatever `accepts` says, for a shortcut that is more than one code and modifier pair.
    Rule(fn(KeyEvent) -> bool),
    /// Every key, for a surface that takes whatever its own bindings leave.
    Any,
}

impl Key {
    /// `code` on its own, which is how most keys arrive.
    pub(crate) const fn plain(code: KeyCode) -> Self {
        Self::Exact(code, KeyModifiers::NONE)
    }

    /// Whether `key` carries this combination. The [`KeyEventKind`] is not part of the match,
    /// because [`resolve`] decides which kinds a table sees.
    fn matches(self, key: KeyEvent) -> bool {
        match self {
            Self::Exact(code, modifiers) => key.code == code && key.modifiers == modifiers,
            Self::AnyModifiers(code) => key.code == code,
            Self::Character => {
                matches!(key.code, KeyCode::Char(ch) if !ch.is_control())
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty()
            }
            Self::Rule(accepts) => accepts(key),
            Self::Any => true,
        }
    }
}

/// One entry of a surface's table.
///
/// `C` is the surface's context: the state a binding's condition reads. Bindings never change
/// it, so a table can be resolved before a handler touches the surface.
pub(crate) struct Binding<I, C> {
    /// The key the binding claims.
    key: Key,
    /// When the binding applies, for the keys whose meaning depends on the state.
    when: fn(&C) -> bool,
    /// What the surface should do.
    intent: I,
    /// Whether holding the key repeats the binding.
    repeat: bool,
}

impl<I: Copy, C> Binding<I, C> {
    /// A binding that applies in every state and only fires on a press.
    pub(crate) const fn new(key: Key, intent: I) -> Self {
        Self {
            key,
            when: always::<C>,
            intent,
            repeat: false,
        }
    }

    /// Restricts the binding to the states `condition` accepts.
    pub(crate) const fn when(self, condition: fn(&C) -> bool) -> Self {
        Self {
            key: self.key,
            when: condition,
            intent: self.intent,
            repeat: self.repeat,
        }
    }

    /// Makes the binding fire while the key is held, not only on its first press.
    pub(crate) const fn repeat(self) -> Self {
        Self {
            key: self.key,
            when: self.when,
            intent: self.intent,
            repeat: true,
        }
    }
}

/// The condition of a binding that applies in every state.
fn always<C>(_: &C) -> bool {
    true
}

/// Returns the intent `key` carries in `context`, or `None` when the table does not claim it.
pub(crate) fn resolve<I: Copy, C>(
    table: &[Binding<I, C>],
    key: KeyEvent,
    context: &C,
) -> Option<I> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    table
        .iter()
        .find(|binding| {
            binding.key.matches(key)
                && (binding.repeat || key.kind == KeyEventKind::Press)
                && (binding.when)(context)
        })
        .map(|binding| binding.intent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Intent {
        Typing,
        Command,
        Fallback,
    }

    #[derive(Default)]
    struct Context {
        typing: bool,
    }

    fn typing(context: &Context) -> bool {
        context.typing
    }

    #[test]
    fn the_first_matching_binding_wins() {
        const TABLE: &[Binding<Intent, Context>] = &[
            Binding::new(
                Key::Exact(KeyCode::Char('x'), KeyModifiers::NONE),
                Intent::Typing,
            )
            .when(typing),
            Binding::new(
                Key::Exact(KeyCode::Char('x'), KeyModifiers::NONE),
                Intent::Command,
            ),
            Binding::new(Key::Any, Intent::Fallback),
        ];
        let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);

        assert_eq!(
            resolve(TABLE, key, &Context { typing: true }),
            Some(Intent::Typing)
        );
        assert_eq!(
            resolve(TABLE, key, &Context::default()),
            Some(Intent::Command)
        );
        assert_eq!(
            resolve(
                TABLE,
                KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
                &Context::default()
            ),
            Some(Intent::Fallback)
        );
    }

    #[test]
    fn a_repeat_only_reaches_bindings_that_opt_into_it() {
        const TABLE: &[Binding<Intent, Context>] = &[
            Binding::new(
                Key::Exact(KeyCode::Char('x'), KeyModifiers::NONE),
                Intent::Typing,
            )
            .repeat(),
            Binding::new(
                Key::Exact(KeyCode::Char('y'), KeyModifiers::NONE),
                Intent::Command,
            ),
        ];
        let repeat = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);

        assert_eq!(
            resolve(TABLE, repeat(KeyCode::Char('x')), &Context::default()),
            Some(Intent::Typing)
        );
        assert_eq!(
            resolve(TABLE, repeat(KeyCode::Char('y')), &Context::default()),
            None
        );
    }

    #[test]
    fn a_release_never_carries_an_intent() {
        const TABLE: &[Binding<Intent, Context>] =
            &[Binding::new(Key::Any, Intent::Fallback).repeat()];

        assert_eq!(
            resolve(
                TABLE,
                KeyEvent::new_with_kind(
                    KeyCode::Char('x'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release
                ),
                &Context::default()
            ),
            None
        );
    }

    #[test]
    fn matching_rules_cover_the_shapes_a_table_needs() {
        let typed = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT);
        let control = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        let paste = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);

        assert!(Key::Character.matches(typed));
        assert!(!Key::Character.matches(control));
        assert!(!Key::Character.matches(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(
            Key::AnyModifiers(KeyCode::Enter)
                .matches(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
        );
        assert!(Key::Exact(KeyCode::Char('v'), KeyModifiers::CONTROL).matches(paste));
        assert!(!Key::Exact(KeyCode::Char('v'), KeyModifiers::SHIFT).matches(paste));
        assert!(Key::Rule(|key| key.modifiers.contains(KeyModifiers::CONTROL)).matches(paste));
        assert!(!Key::Rule(|key| key.modifiers.contains(KeyModifiers::CONTROL)).matches(typed));
    }
}
