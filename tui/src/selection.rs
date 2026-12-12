use std::ops::Range;
use std::rc::Rc;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{layout::Rect, style::Modifier, text::Line};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    row: usize,
    column: usize,
}

#[derive(Default)]
pub(super) struct Selection {
    lines: Rc<[Line<'static>]>,
    content_starts: Rc<[usize]>,
    source_text: Rc<str>,
    source_ranges: Rc<[Option<Range<usize>>]>,
    extra_lines: usize,
    area: Rect,
    scroll: usize,
    anchor: Option<Position>,
    focus: Option<Position>,
    pointer: Option<(u16, u16)>,
    dragging: bool,
}

impl Selection {
    pub(super) fn clear(&mut self) {
        self.anchor = None;
        self.focus = None;
        self.pointer = None;
        self.dragging = false;
    }

    pub(super) fn active(&self) -> bool {
        self.anchor.is_some()
    }

    #[cfg(test)]
    pub(super) fn set_content_starts(&mut self, content_starts: Vec<usize>) {
        self.content_starts = Rc::from(content_starts);
    }

    /// Keep document coordinates stable while output arrives or the viewport scrolls.
    #[cfg(test)]
    pub(super) fn update(
        &mut self,
        lines: &[Line<'_>],
        area: Rect,
        history_scroll: usize,
    ) -> usize {
        let lines: Rc<[Line<'static>]> = Rc::from(
            lines
                .iter()
                .map(|line| Line::from(line.to_string()))
                .collect::<Vec<_>>(),
        );
        let source_ranges = Rc::from(vec![None; lines.len()]);
        self.update_rendered(
            lines,
            Rc::clone(&self.content_starts),
            Rc::from(""),
            source_ranges,
            0,
            area,
            history_scroll,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_rendered(
        &mut self,
        lines: Rc<[Line<'static>]>,
        content_starts: Rc<[usize]>,
        source_text: Rc<str>,
        source_ranges: Rc<[Option<Range<usize>>]>,
        extra_lines: usize,
        area: Rect,
        history_scroll: usize,
    ) -> usize {
        if let Some((_, end)) = self.range()
            && (area.width != self.area.width
                || (!Rc::ptr_eq(&lines, &self.lines)
                    && lines.get(..=end.row) != self.lines.get(..=end.row)))
        {
            // Reflow or an edit before the selection invalidates its coordinates.
            self.clear();
        }
        let max_scroll = lines
            .len()
            .saturating_add(extra_lines)
            .saturating_sub(usize::from(area.height));
        let scroll = if self.active() {
            self.scroll
        } else {
            max_scroll.saturating_sub(history_scroll)
        };
        self.scroll = scroll.min(max_scroll);
        self.lines = lines;
        self.content_starts = content_starts;
        self.source_text = source_text;
        self.source_ranges = source_ranges;
        self.extra_lines = extra_lines;
        self.area = area;
        if self.dragging
            && let Some((x, y)) = self.pointer
        {
            self.focus = self.position(x, y);
        }
        self.scroll
    }

    pub(super) fn scroll_lines(&mut self, lines: i16) {
        self.scroll = self.scroll.saturating_add_signed(-isize::from(lines)).min(
            self.lines
                .len()
                .saturating_add(self.extra_lines)
                .saturating_sub(usize::from(self.area.height)),
        );
    }

    fn position(&self, x: u16, y: u16) -> Option<Position> {
        if self.lines.is_empty() || self.area.is_empty() {
            return None;
        }
        Some(Position {
            row: (self.scroll
                + usize::from(y.clamp(self.area.y, self.area.bottom() - 1) - self.area.y))
            .min(self.lines.len() - 1),
            column: usize::from(x.clamp(self.area.x, self.area.right()) - self.area.x),
        })
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.clear();
                if self.area.contains((mouse.column, mouse.row).into()) {
                    self.anchor = self.position(mouse.column, mouse.row);
                    self.focus = self.anchor;
                    self.pointer = Some((mouse.column, mouse.row));
                    self.dragging = self.active();
                }
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if self.dragging =>
            {
                self.pointer = Some((mouse.column, mouse.row));
                self.focus = self.position(mouse.column, mouse.row);
                if matches!(mouse.kind, MouseEventKind::Up(_)) {
                    self.dragging = false;
                    if self.anchor == self.focus {
                        self.clear();
                    }
                }
            }
            _ => {}
        }
    }

    fn range(&self) -> Option<(Position, Position)> {
        let (anchor, focus) = (self.anchor?, self.focus?);
        Some((anchor.min(focus), anchor.max(focus)))
    }

    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let (start, end) = self.range()?;
        if start == end || row < start.row || row > end.row {
            return None;
        }
        let mut left = if row == start.row { start.column } else { 0 };
        let right = if row == end.row {
            end.column
        } else {
            usize::MAX
        };
        // Role markers are part of the rendered line but should never be selected.
        if let Some(line) = self.lines.get(row) {
            let line = line.to_string();
            let marker_width = ["• ", "▎ "]
                .into_iter()
                .find(|marker| line.starts_with(marker))
                .map_or(0, UnicodeWidthStr::width);
            left = left.max(marker_width);
        }
        left = left.max(self.content_starts.get(row).copied().unwrap_or(0));
        Some((left, right))
    }

    pub(super) fn text(&self) -> Option<String> {
        let (start, end) = self.range()?;
        if start == end {
            return None;
        }
        if let Some((source_start, source_end)) = self.source_selection(start.row, end.row)
            && let Some(text) = self.source_text.get(source_start..source_end)
            && !text.trim().is_empty()
        {
            return Some(text.to_owned());
        }
        let mut selected: Vec<String> = Vec::new();
        for row in start.row..=end.row {
            let (left, right) = self.columns(row)?;
            let line = self.lines.get(row)?.to_string();
            if left >= right {
                continue;
            }
            let mut column = 0;
            let mut text = String::new();
            for grapheme in line.graphemes(true) {
                let width = grapheme.width();
                if column < right && column + width > left {
                    text.push_str(grapheme);
                }
                column += width;
                if column >= usize::from(self.area.width) {
                    break;
                }
            }
            selected.push(text.trim_end().to_owned());
        }
        let text = selected.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }

    fn source_selection(&self, start_row: usize, end_row: usize) -> Option<(usize, usize)> {
        let mut selected_start = None;
        let mut selected_end = 0;
        for row in start_row..=end_row {
            let source = self.source_ranges.get(row)?.as_ref();
            let (left, right) = self.columns(row)?;
            let line = self.lines.get(row)?.to_string();
            let mut column = 0;
            let mut byte = 0;
            let mut row_start = None;
            let mut row_end = 0;
            let mut selected_text = String::new();
            for grapheme in line.graphemes(true) {
                let width = grapheme.width();
                if column < right
                    && column + width > left
                    && column >= self.content_starts.get(row).copied().unwrap_or(0)
                {
                    row_start.get_or_insert(byte);
                    row_end = byte + grapheme.len();
                    selected_text.push_str(grapheme);
                }
                column += width;
                byte += grapheme.len();
                if column >= usize::from(self.area.width) {
                    break;
                }
            }
            let Some(row_start) = row_start else {
                continue;
            };
            let source = source?;
            let prefix_bytes = ["• ", "▎ "]
                .into_iter()
                .find(|prefix| line.starts_with(prefix))
                .map_or_else(|| usize::from(line.starts_with("  ")) * 2, str::len);
            let mapped = source.start + row_start.saturating_sub(prefix_bytes)
                ..source.start + row_end.saturating_sub(prefix_bytes);
            if self.source_text.get(mapped.clone())? != selected_text {
                return None;
            }
            selected_start =
                Some(selected_start.map_or(mapped.start, |value: usize| value.min(mapped.start)));
            selected_end = selected_end.max(mapped.end);
        }
        selected_start.map(|start| (start, selected_end))
    }

    pub(super) fn highlight(&self, frame: &mut ratatui::Frame<'_>) {
        for y in self.area.y..self.area.bottom() {
            let row = self.scroll + usize::from(y - self.area.y);
            let Some((left, right)) = self.columns(row) else {
                continue;
            };
            let Some(line) = self.lines.get(row) else {
                continue;
            };
            let line = line.to_string();
            let mut column = 0;
            for grapheme in line.graphemes(true) {
                let width = grapheme.width();
                if column < right && column + width > left {
                    for x in column..(column + width).min(usize::from(self.area.width)) {
                        let cell = &mut frame.buffer_mut()[(self.area.x + x as u16, y)];
                        cell.modifier.remove(Modifier::DIM | Modifier::HIDDEN);
                        cell.modifier.insert(Modifier::REVERSED);
                    }
                }
                column += width;
                if column >= usize::from(self.area.width) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }

    fn drag(selection: &mut Selection, start: (u16, u16), end: (u16, u16)) {
        selection.mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            start.0,
            start.1,
        ));
        selection.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), end.0, end.1));
        selection.mouse(mouse(MouseEventKind::Up(MouseButton::Left), end.0, end.1));
    }

    #[test]
    fn reverse_multiline_drag_keeps_blank_lines_and_indentation() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("hello"), Line::from(""), Line::from("  world  ")];
        selection.update(&lines, Rect::new(2, 1, 12, 3), 0);
        drag(&mut selection, (9, 3), (3, 1));
        assert_eq!(selection.text().as_deref(), Some("ello\n\n  world"));
        drag(&mut selection, (3, 1), (9, 3));
        assert_eq!(selection.text().as_deref(), Some("ello\n\n  world"));
    }

    #[test]
    fn copied_transcript_omits_role_markers_but_keeps_both_messages() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("▎ I know"), Line::from("• Here is the answer")];
        let area = Rect::new(0, 0, 24, 2);
        selection.update(&lines, area, 0);
        drag(&mut selection, (0, 0), (12, 1));
        assert_eq!(selection.text().as_deref(), Some("I know\nHere is th"));
    }

    #[test]
    fn copied_wrapped_assistant_text_uses_source_ranges() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("• a long"), Line::from("  agent response")];
        let area = Rect::new(0, 0, 20, 2);
        selection.update_rendered(
            Rc::from(lines),
            Rc::from(vec![2, 2]),
            Rc::from("a long agent response"),
            Rc::from(vec![Some(0..6), Some(7..21)]),
            0,
            area,
            0,
        );
        drag(&mut selection, (0, 0), (16, 1));
        assert_eq!(selection.source_selection(0, 1), Some((0, 21)));
        assert_eq!(selection.text().as_deref(), Some("a long agent response"));
    }

    #[test]
    fn copied_long_tokens_keep_their_source_text_across_visual_wraps() {
        for source in ["abcdefghijklmno", "one two three four"] {
            let crate::markdown::RenderedMarkdown {
                lines,
                source_ranges,
                logical_text: source_text,
                ..
            } = crate::markdown::render(source, 10, ratatui::style::Style::default());
            let area = Rect::new(0, 0, 10, lines.len() as u16);
            let mut selection = Selection::default();
            selection.update_rendered(
                Rc::from(lines.clone()),
                Rc::from(vec![2; lines.len()]),
                Rc::from(source_text),
                Rc::from(source_ranges.into_iter().map(Some).collect::<Vec<_>>()),
                0,
                area,
                0,
            );
            drag(&mut selection, (0, 0), (9, lines.len() as u16 - 1));
            assert_eq!(selection.text().as_deref(), Some(source));
        }
    }

    #[test]
    fn selecting_only_the_role_marker_copies_no_marker() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("▎ prompt"), Line::from("• answer")];
        let area = Rect::new(0, 0, 12, 2);
        selection.update(&lines, area, 0);
        drag(&mut selection, (0, 0), (1, 0));
        assert_eq!(selection.text(), None);
    }

    #[test]
    fn highlight_skips_role_markers() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("▎ prompt"), Line::from("• answer")];
        let area = Rect::new(0, 0, 12, 2);
        selection.update(&lines, area, 0);
        drag(&mut selection, (0, 0), (8, 1));
        let mut terminal = Terminal::new(TestBackend::new(12, 2)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(lines.clone()), area);
                selection.highlight(frame);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(!buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(2, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(0, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(1, 1)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(2, 1)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn continuation_indent_is_not_selected_but_code_indentation_is_preserved() {
        let mut selection = Selection::default();
        let lines = vec![
            Line::from("• first"),
            Line::from("  continuation"),
            Line::from("      code"),
        ];
        let area = Rect::new(0, 0, 20, 3);
        selection.update(&lines, area, 0);
        selection.set_content_starts(vec![2, 2, 2]);
        drag(&mut selection, (0, 0), (10, 2));
        assert_eq!(
            selection.text().as_deref(),
            Some("first\ncontinuation\n    code")
        );
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(lines.clone()), area);
                selection.highlight(frame);
            })
            .unwrap();
        for row in 0..3 {
            assert!(
                !terminal.backend().buffer()[(0, row)]
                    .modifier
                    .contains(Modifier::REVERSED)
            );
            assert!(
                !terminal.backend().buffer()[(1, row)]
                    .modifier
                    .contains(Modifier::REVERSED)
            );
            assert!(
                terminal.backend().buffer()[(2, row)]
                    .modifier
                    .contains(Modifier::REVERSED)
            );
        }
    }

    #[test]
    fn selection_and_highlighting_keep_wide_and_combining_graphemes_whole() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("a你e\u{301}👨‍👩‍👧‍👦z")];
        let area = Rect::new(0, 0, 12, 1);
        selection.update(&lines, area, 0);
        // Start inside the second cell of the Chinese character and end inside the emoji.
        drag(&mut selection, (2, 0), (5, 0));
        assert_eq!(selection.text().as_deref(), Some("你e\u{301}👨‍👩‍👧‍👦"));
        let mut terminal = Terminal::new(TestBackend::new(12, 1)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(lines.clone()), area);
                selection.highlight(frame);
                for column in 1..6 {
                    assert!(
                        frame.buffer_mut()[(column, 0)]
                            .modifier
                            .contains(Modifier::REVERSED)
                    );
                }
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(!buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        // The test backend stores only the leading cell of a wide grapheme.
        for column in [1, 3, 4] {
            assert!(buffer[(column, 0)].modifier.contains(Modifier::REVERSED));
        }
        assert!(!buffer[(6, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn clicks_and_drags_outside_the_transcript_do_not_select_input() {
        let mut selection = Selection::default();
        selection.update(&[Line::from("hello")], Rect::new(0, 0, 5, 1), 0);
        drag(&mut selection, (0, 0), (0, 0));
        assert!(!selection.active());
        drag(&mut selection, (0, 2), (4, 0));
        assert!(!selection.active());
        drag(&mut selection, (1, 0), (20, 3));
        assert_eq!(selection.text().as_deref(), Some("ello"));
    }

    #[test]
    fn scrolling_extends_a_drag_and_new_output_does_not_move_the_viewport() {
        let mut selection = Selection::default();
        let mut lines: Vec<Line<'static>> = ["zero", "one", "two", "three"]
            .into_iter()
            .map(Line::from)
            .collect();
        let area = Rect::new(0, 0, 10, 2);
        assert_eq!(selection.update(&lines, area, 0), 2);
        selection.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 0));
        selection.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 2, 1));
        selection.scroll_lines(2);
        assert_eq!(selection.update(&lines, area, 0), 0);
        selection.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 2, 1));
        assert_eq!(selection.text().as_deref(), Some("e\ntw"));
        lines.push(Line::from("four"));
        assert_eq!(selection.update(&lines, area, 0), 0);
        assert_eq!(selection.text().as_deref(), Some("e\ntw"));
        selection.scroll_lines(-3);
        assert_eq!(selection.update(&lines, area, 0), 3);
        assert_eq!(selection.text().as_deref(), Some("e\ntw"));
    }

    #[test]
    fn reflow_or_changed_selected_content_clears_coordinates() {
        let mut selection = Selection::default();
        let lines = vec![Line::from("first"), Line::from("second")];
        let area = Rect::new(0, 0, 10, 2);
        selection.update(&lines, area, 0);
        drag(&mut selection, (0, 0), (3, 0));
        // Height changes do not reflow text.
        selection.update(&lines, Rect::new(0, 0, 10, 1), 0);
        assert_eq!(selection.text().as_deref(), Some("fir"));
        selection.update(&lines, Rect::new(0, 0, 9, 1), 0);
        assert!(!selection.active());
        selection.update(&lines, area, 0);
        drag(&mut selection, (0, 0), (3, 0));
        selection.update(&[Line::from("edited"), Line::from("second")], area, 0);
        assert!(!selection.active());
    }
}
