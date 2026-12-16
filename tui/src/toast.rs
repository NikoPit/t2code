use std::time::Duration;

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Clear, Paragraph},
};
use tokio::time::Instant;
use unicode_width::UnicodeWidthStr;

use super::wrapping::{truncate_with_ellipsis, wrap_with_indent};

const ERROR_TOAST_DURATION: Duration = Duration::from_secs(5);
const WARNING_TOAST_DURATION: Duration = Duration::from_secs(3);
const MAX_VISIBLE_TOASTS: usize = 3;
const MAX_TOAST_WIDTH: u16 = 56;
const MAX_TOAST_LINES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToastKind {
    Warning,
    Error,
}

impl ToastKind {
    fn duration(self) -> Duration {
        match self {
            Self::Warning => WARNING_TOAST_DURATION,
            Self::Error => ERROR_TOAST_DURATION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Toast {
    pub(crate) kind: ToastKind,
    pub(crate) message: String,
    pub(crate) expires_at: Instant,
}

impl Toast {
    /// Creates a toast that expires after the duration of its kind.
    pub(crate) fn new(kind: ToastKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into().trim().to_owned(),
            expires_at: Instant::now() + kind.duration(),
        }
    }

    /// Creates an error toast.
    pub(crate) fn error(message: impl Into<String>) -> Self {
        Self::new(ToastKind::Error, message)
    }
}

#[derive(Default)]
pub(crate) struct Toasts {
    items: Vec<Toast>,
}

impl Toasts {
    pub(crate) fn error(&mut self, message: impl Into<String>) {
        self.push(Toast::error(message));
    }

    #[cfg(test)]
    pub(crate) fn warning(&mut self, message: impl Into<String>) {
        self.push(Toast::new(ToastKind::Warning, message));
    }

    /// Shows `toast`, replacing an identical one and dropping the oldest beyond the limit.
    pub(crate) fn push(&mut self, toast: Toast) {
        if toast.message.is_empty() {
            return;
        }
        self.prune_expired(Instant::now());
        self.items
            .retain(|existing| !(existing.kind == toast.kind && existing.message == toast.message));
        self.items.push(toast);
        if self.items.len() > MAX_VISIBLE_TOASTS {
            let overflow = self.items.len() - MAX_VISIBLE_TOASTS;
            self.items.drain(..overflow);
        }
    }

    pub(crate) fn prune_expired(&mut self, now: Instant) {
        self.items.retain(|toast| toast.expires_at > now);
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.items.iter().map(|toast| toast.expires_at).min()
    }

    /// Clears all active toasts and returns `true` if at least one toast was dismissed.
    pub(crate) fn clear(&mut self) -> bool {
        let had_toasts = !self.items.is_empty();
        self.items.clear();
        had_toasts
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn items(&self) -> &[Toast] {
        &self.items
    }

    pub(crate) fn draw(
        &self,
        frame: &mut ratatui::Frame<'_>,
        quit_pending: bool,
        reserved_top_left_width: u16,
    ) {
        let area = frame.area();
        if area.height == 0 {
            return;
        }
        let mut cursor_y = area.y;
        let max_box_width = area
            .width
            .saturating_sub(reserved_top_left_width)
            .min(MAX_TOAST_WIDTH);
        if max_box_width < 6 {
            return;
        }

        let entries = quit_pending
            .then_some((ToastKind::Warning, "Press Ctrl+C again to quit"))
            .into_iter()
            .chain(
                self.items
                    .iter()
                    .rev()
                    .map(|toast| (toast.kind, toast.message.as_str())),
            )
            .take(MAX_VISIBLE_TOASTS);

        for (kind, message) in entries {
            // Layout per line: " " + message + padding + " 🮈"
            let chrome_width = 3;
            let max_text_width = max_box_width.saturating_sub(chrome_width).max(1);
            let wrapped = wrap_toast_message(message, max_text_width);
            let text_width = wrapped
                .iter()
                .map(|line| UnicodeWidthStr::width(line.as_str()) as u16)
                .max()
                .unwrap_or(0);
            let box_width = text_width.saturating_add(chrome_width).min(max_box_width);
            let box_height = wrapped.len() as u16;
            if cursor_y.saturating_add(box_height) > area.bottom() {
                break;
            }
            let rect = Rect::new(
                area.right().saturating_sub(box_width),
                cursor_y,
                box_width,
                box_height,
            );
            frame.render_widget(Clear, rect);
            let color = match kind {
                ToastKind::Error => Color::Red,
                ToastKind::Warning => Color::Yellow,
            };
            let accent_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
            let text_style = Style::default().fg(color);
            let lines = wrapped
                .into_iter()
                .map(|line| {
                    let line_width = UnicodeWidthStr::width(line.as_str()) as u16;
                    let pad = usize::from(text_width.saturating_sub(line_width));
                    let mut spans = vec![Span::raw(" "), Span::styled(line, text_style)];
                    if pad > 0 {
                        spans.push(Span::raw(" ".repeat(pad)));
                    }
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled("🮈", accent_style));
                    Line::from(spans)
                })
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(Text::from(lines)), rect);
            cursor_y = cursor_y.saturating_add(box_height + 1);
        }
    }
}

fn wrap_toast_message(message: &str, width: u16) -> Vec<String> {
    let clean = strip_ansi_escapes::strip_str(message);
    let mut lines = Vec::new();
    for raw_line in clean.lines() {
        lines.extend(wrap_with_indent(raw_line, width, "", ""));
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    if lines.len() > MAX_TOAST_LINES {
        let overflow = lines[MAX_TOAST_LINES - 1..].join(" ");
        lines.truncate(MAX_TOAST_LINES - 1);
        lines.push(truncate_with_ellipsis(&overflow, width));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn toasts_deduplicate_cap_count_and_prune_expired() {
        let mut toasts = Toasts::default();
        toasts.error("first");
        toasts.error("second");
        toasts.error("first");
        assert_eq!(toasts.items().len(), 2);
        assert_eq!(toasts.items()[0].message, "second");
        assert_eq!(toasts.items()[1].message, "first");

        toasts.warning("third");
        toasts.error("fourth");
        assert_eq!(toasts.items().len(), MAX_VISIBLE_TOASTS);
        assert_eq!(
            toasts
                .items()
                .iter()
                .map(|toast| toast.message.as_str())
                .collect::<Vec<_>>(),
            ["first", "third", "fourth"]
        );

        let after_all = toasts.items().last().unwrap().expires_at + Duration::from_secs(1);
        toasts.prune_expired(after_all);
        assert!(toasts.items().is_empty());
        assert!(toasts.next_deadline().is_none());
    }

    #[test]
    fn toasts_render_in_top_right_and_wrap_long_messages() {
        let mut toasts = Toasts::default();
        toasts.error("Could not create thread. The worktree was kept at /tmp/example/worktree");
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| toasts.draw(frame, true, 0)).unwrap();

        let buffer = terminal.backend().buffer();
        let text = (0..12)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Press Ctrl+C again to quit 🮈"));
        assert!(text.contains("Could not create thread. The worktree was kept at 🮈"));
        assert!(text.contains("/tmp/example/worktree"));
        assert_eq!(buffer[(79, 0)].symbol(), "🮈");
        assert_eq!(buffer[(79, 0)].fg, Color::Yellow);
        assert_eq!(buffer[(79, 2)].symbol(), "🮈");
        assert_eq!(buffer[(79, 2)].fg, Color::Red);
        assert_eq!(buffer[(79, 3)].symbol(), "🮈");
        assert_eq!(buffer[(79, 3)].fg, Color::Red);
    }

    #[test]
    fn toasts_skip_rendering_on_tiny_terminals_without_panicking() {
        let mut toasts = Toasts::default();
        toasts.error("boom");
        let mut terminal = Terminal::new(TestBackend::new(4, 2)).unwrap();
        terminal.draw(|frame| toasts.draw(frame, true, 0)).unwrap();
    }
}
