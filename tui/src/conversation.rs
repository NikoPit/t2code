use std::{cell::RefCell, path::Path, rc::Rc, sync::LazyLock};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use ratatui_textarea::{TextArea, WrapMode};
use syntect::{
    easy::HighlightLines,
    highlighting::{FontStyle, ThemeSet},
    parsing::SyntaxSet,
};

use t2code_app::conversation::{ThreadSession, TranscriptContent};
use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, FileChangeKind, Harness,
    HarnessThread,
};
use unicode_width::UnicodeWidthStr;

use super::wrapping::{
    ACTIVITY_INDENT, display_path, ellipsis_line, truncate_with_ellipsis, wrap_styled_line,
    wrap_with_indent,
};
use super::{Screen, Tui};

pub(super) struct ConversationView {
    pub(super) input: TextArea<'static>,
    pub(super) history_scroll: u16,
    pub(super) full_activity_details: bool,
    pub(super) selection: RefCell<super::selection::Selection>,
    transcript_cache: RefCell<TranscriptRenderCache>,
    prompt_history: Vec<String>,
    prompt_history_index: Option<usize>,
    prompt_history_draft: Option<String>,
}

#[derive(Default)]
struct TranscriptRenderCache {
    key: Option<(u16, bool)>,
    lines: Rc<[Line<'static>]>,
    content_starts: Rc<[usize]>,
}

impl Default for ConversationView {
    fn default() -> Self {
        Self {
            input: prompt_editor(),
            history_scroll: 0,
            full_activity_details: false,
            selection: RefCell::default(),
            transcript_cache: RefCell::default(),
            prompt_history: Vec::new(),
            prompt_history_index: None,
            prompt_history_draft: None,
        }
    }
}

impl ConversationView {
    pub(super) fn clear_prompt(&mut self) {
        self.selection.get_mut().clear();
        self.input = prompt_editor();
        self.history_scroll = 0;
        self.prompt_history.clear();
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    fn set_input_text(&mut self, text: &str) {
        self.input = prompt_editor();
        self.input.insert_str(text);
    }

    pub(super) fn toggle_activity_details(&mut self) {
        self.full_activity_details = !self.full_activity_details;
    }

    pub(super) fn invalidate_transcript_cache(&self) {
        self.transcript_cache.borrow_mut().key = None;
    }

    pub(super) fn scroll_history_lines(&mut self, lines: i16) {
        if self.selection.borrow().active() {
            self.selection.get_mut().scroll_lines(lines);
            return;
        }
        if lines > 0 {
            self.history_scroll = self.history_scroll.saturating_add(lines as u16);
        } else {
            self.history_scroll = self.history_scroll.saturating_sub(lines.unsigned_abs());
        }
    }

    pub(super) fn draw(
        &self,
        frame: &mut ratatui::Frame<'_>,
        conversation: &ThreadSession,
        working_dir: &Path,
        spinner_frame: usize,
        quit_pending: bool,
        harness_name: &str,
    ) {
        let has_approval = !conversation.approvals.is_empty();
        let status_height = u16::from(quit_pending || conversation.status.is_some());
        let pending_lines = pending_follow_up_lines(conversation, frame.area().width);
        let pending_height = pending_lines.len().min(5) as u16;
        let footer_height = 1;
        let max_composer_height = frame
            .area()
            .height
            .saturating_sub(status_height + pending_height + footer_height + 1);
        let composer_height = if has_approval {
            6.min(max_composer_height)
        } else {
            let input_width = frame.area().width.saturating_sub(2);
            let input_height = wrapped_input_line_count(self.input.lines(), input_width)
                .min(usize::from(u16::MAX - 2)) as u16;
            input_height.saturating_add(2).min(max_composer_height)
        };
        let areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(status_height),
                Constraint::Length(pending_height),
                Constraint::Length(composer_height),
                Constraint::Length(footer_height),
            ])
            .split(frame.area());

        self.draw_transcript(frame, areas[0], conversation);
        if quit_pending {
            super::status::draw_quit_confirmation(frame, areas[1]);
        } else if let Some(status) = conversation.status.as_ref() {
            super::status::draw_run(frame, areas[1], status, spinner_frame);
        }
        if pending_height > 0 {
            frame.render_widget(
                Paragraph::new(pending_lines).wrap(Wrap { trim: false }),
                areas[2],
            );
        }
        if let Some(approval) = conversation.approvals.front() {
            frame.render_widget(
                Paragraph::new(format!("Allow once? y / n\n{}", approval.description))
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(Color::Yellow)),
                    ),
                areas[3],
            );
        } else {
            let input_area = areas[3].inner(Margin {
                horizontal: 0,
                vertical: 1,
            });
            frame.render_widget(
                Paragraph::new("›").style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Rect::new(
                    input_area.x,
                    input_area.y,
                    2.min(input_area.width),
                    input_area.height,
                ),
            );
            frame.render_widget(
                &self.input,
                Rect::new(
                    input_area.x.saturating_add(2),
                    input_area.y,
                    input_area.width.saturating_sub(2),
                    input_area.height,
                ),
            );
        }
        let working_dir = conversation
            .current_thread
            .as_ref()
            .and_then(|thread| thread.working_dir.as_deref())
            .unwrap_or(working_dir);
        draw_footer(
            frame,
            areas[4],
            working_dir,
            conversation.current_thread.as_ref(),
            harness_name,
        );
    }

    fn draw_transcript(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        conversation: &ThreadSession,
    ) {
        let key = (area.width, self.full_activity_details);
        let mut cache = self.transcript_cache.borrow_mut();
        if cache.key != Some(key) {
            let (lines, content_starts) =
                render_transcript(conversation, area.width, self.full_activity_details);
            cache.lines = Rc::from(lines);
            cache.content_starts = Rc::from(content_starts);
            cache.key = Some(key);
        }

        let mut selection = self.selection.borrow_mut();
        let scroll = selection.update_rendered(
            Rc::clone(&cache.lines),
            Rc::clone(&cache.content_starts),
            area,
            self.history_scroll,
        );
        let visible_lines = cache
            .lines
            .iter()
            .skip(usize::from(scroll))
            .take(usize::from(area.height))
            .cloned()
            .collect::<Vec<_>>();
        drop(cache);

        frame.render_widget(Paragraph::new(Text::from(visible_lines)), area);
        selection.highlight(frame);
    }
}

fn render_transcript(
    conversation: &ThreadSession,
    width: u16,
    full_activity_details: bool,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut lines = Vec::new();
    let mut content_starts = Vec::new();
    for entry in &conversation.transcript {
        let (text, marker, text_style) = match &entry.content {
            TranscriptContent::User { text } => (
                text.as_str(),
                Some((
                    "▎ ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            TranscriptContent::Assistant { text } => {
                lines.extend(super::markdown::render(
                    text,
                    width,
                    Style::default().fg(Color::White),
                ));
                content_starts.resize(lines.len(), 2);
                lines.push(Line::default());
                content_starts.push(0);
                continue;
            }
            TranscriptContent::System { text } => (text.as_str(), None, Style::default()),
            TranscriptContent::Activity(activity) => {
                lines.extend(render_activity(activity, width, full_activity_details));
                content_starts.resize(lines.len(), 0);
                lines.push(Line::default());
                content_starts.push(0);
                continue;
            }
        };

        let text = strip_ansi_escapes::strip_str(text);
        let indent = marker.map_or("", |(marker, _)| marker);
        for text_line in text.lines() {
            for wrapped_line in wrap_with_indent(text_line, width, indent, indent) {
                let content = wrapped_line.strip_prefix(indent).unwrap_or(&wrapped_line);
                let mut spans = Vec::new();
                if let Some((marker, style)) = marker {
                    spans.push(Span::styled(marker, style));
                }
                spans.push(Span::styled(content.to_owned(), text_style));
                lines.push(Line::from(spans));
                content_starts.push(UnicodeWidthStr::width(indent));
            }
        }
        lines.push(Line::default());
        content_starts.push(0);
    }
    (lines, content_starts)
}

impl Tui {
    pub(super) fn open_conversation(&mut self) {
        self.app.conversation.mark_focused_completion_seen();
        self.conversation = ConversationView::default();
        self.screen = Screen::Conversation;
    }

    pub(super) async fn handle_conversation_event(&mut self, event: Event, harness: &impl Harness) {
        match event {
            Event::Key(key) => self.handle_conversation_key(key, harness).await,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.conversation.scroll_history_lines(3),
                MouseEventKind::ScrollDown => self.conversation.scroll_history_lines(-3),
                _ => self.conversation.selection.get_mut().mouse(mouse),
            },
            Event::Paste(text)
                if self
                    .app
                    .conversation
                    .focused_session()
                    .expect("thread is open")
                    .approvals
                    .is_empty() =>
            {
                self.conversation.input.insert_str(text);
            }
            _ => {}
        }
    }

    async fn handle_conversation_key(&mut self, key: KeyEvent, harness: &impl Harness) {
        if key.code == KeyCode::Esc && self.conversation.selection.borrow().active() {
            self.conversation.selection.get_mut().clear();
            return;
        }
        if key.code == KeyCode::Esc {
            if !self.app.cancel_run() {
                self.show_threads();
            }
            return;
        }

        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.conversation.toggle_activity_details();
            return;
        }

        if key.code == KeyCode::Left
            && key.modifiers.is_empty()
            && self
                .conversation
                .input
                .lines()
                .iter()
                .all(|line| line.is_empty())
        {
            self.show_threads();
            return;
        }

        if !self
            .app
            .conversation
            .focused_session()
            .expect("thread is open")
            .approvals
            .is_empty()
        {
            self.handle_approval_key(key).await;
            return;
        }

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.conversation.input.insert_newline();
            } else {
                self.submit_prompt(harness).await;
            }
            return;
        }

        if !self.handle_history_scroll_key(key.code) && !self.handle_prompt_history_key(key) {
            self.conversation.input.input(key);
        }
    }

    fn handle_history_scroll_key(&mut self, key: KeyCode) -> bool {
        let lines = match key {
            KeyCode::PageUp => 5,
            KeyCode::PageDown => -5,
            _ => return false,
        };
        self.conversation.scroll_history_lines(lines);
        true
    }

    fn handle_prompt_history_key(&mut self, key: KeyEvent) -> bool {
        if !key.modifiers.is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Up if self.conversation.input.cursor().0 == 0 => {
                if self.conversation.prompt_history_index.is_none() {
                    let history = self
                        .app
                        .conversation
                        .focused_session()
                        .expect("thread is open")
                        .transcript
                        .iter()
                        .filter_map(|entry| match &entry.content {
                            TranscriptContent::User { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if history.is_empty() {
                        return false;
                    }
                    self.conversation.prompt_history = history;
                    self.conversation.prompt_history_draft =
                        Some(self.conversation.input.lines().join("\n"));
                    self.conversation.prompt_history_index =
                        Some(self.conversation.prompt_history.len() - 1);
                } else if let Some(index) = self.conversation.prompt_history_index.as_mut() {
                    *index = index.saturating_sub(1);
                }

                if let Some(index) = self.conversation.prompt_history_index {
                    let prompt = self.conversation.prompt_history[index].clone();
                    self.conversation.set_input_text(&prompt);
                }
                true
            }
            KeyCode::Down
                if self.conversation.prompt_history_index.is_some()
                    && self.conversation.input.cursor().0 + 1
                        >= self.conversation.input.lines().len() =>
            {
                let index = self
                    .conversation
                    .prompt_history_index
                    .expect("history navigation is active");
                if index + 1 < self.conversation.prompt_history.len() {
                    self.conversation.prompt_history_index = Some(index + 1);
                    let prompt = self.conversation.prompt_history[index + 1].clone();
                    self.conversation.set_input_text(&prompt);
                } else {
                    let draft = self
                        .conversation
                        .prompt_history_draft
                        .take()
                        .unwrap_or_default();
                    self.conversation.prompt_history.clear();
                    self.conversation.prompt_history_index = None;
                    self.conversation.set_input_text(&draft);
                }
                true
            }
            _ => false,
        }
    }

    async fn handle_approval_key(&mut self, key: KeyEvent) {
        if self.handle_history_scroll_key(key.code) {
            return;
        }
        let decision = match key.code {
            KeyCode::Char('y' | 'Y') => Some(ApprovalDecision::Allow),
            KeyCode::Char('n' | 'N') => Some(ApprovalDecision::Deny),
            _ => None,
        };
        if let (Some(decision), Some(approval)) = (
            decision,
            self.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .approvals
                .front(),
        ) {
            let id = approval.id.clone();
            self.app.respond_to_approval(id, decision).await;
        }
    }

    async fn submit_prompt(&mut self, harness: &impl Harness) {
        let prompt = self.conversation.input.lines().join("\n");
        if self.app.submit_prompt(prompt, harness).await {
            self.conversation.invalidate_transcript_cache();
            self.conversation.clear_prompt();
        }
    }
}

fn prompt_editor() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::WordOrGlyph);
    input.set_cursor_line_style(Style::default());
    input.set_block(ratatui::widgets::Block::default());
    input
}

fn wrapped_input_line_count(lines: &[String], width: u16) -> usize {
    let width = usize::from(width.max(1));
    lines
        .iter()
        .map(|line| {
            let display_width = line
                .split('\t')
                .enumerate()
                .fold(0, |width, (index, part)| {
                    let width = if index == 0 {
                        width
                    } else {
                        width + (4 - width % 4)
                    };
                    width + UnicodeWidthStr::width(part)
                });
            let minimum_rows = display_width.max(1).div_ceil(width);
            let wrapped_rows =
                textwrap::wrap(line, textwrap::Options::new(width).break_words(true)).len();
            minimum_rows.max(wrapped_rows)
        })
        .sum::<usize>()
        .max(1)
}

fn pending_follow_up_lines(conversation: &ThreadSession, width: u16) -> Vec<Line<'static>> {
    if conversation.pending_follow_ups.is_empty() || width == 0 {
        return Vec::new();
    }

    let pending = &conversation.pending_follow_ups;
    let mut lines = Vec::new();
    let first_visible = pending.len().saturating_sub(2);
    if first_visible > 0 {
        let noun = if first_visible == 1 {
            "follow-up"
        } else {
            "follow-ups"
        };
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("{first_visible} earlier {noun}"), width),
            Style::default().fg(Color::DarkGray),
        )));
    }
    for follow_up in &pending[first_visible..] {
        let label = if follow_up.error.is_some() {
            "(Send failed)"
        } else {
            "(Follow-up)"
        };
        let label_width = UnicodeWidthStr::width(label) as u16;
        let show_label = width >= label_width + 4;
        let text_width = if show_label {
            width - label_width - 1
        } else {
            width
        };
        let preview = follow_up
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let marker = if text_width == 1 { "›" } else { "› " };
        let marker_width = UnicodeWidthStr::width(marker) as u16;
        let text = truncate_with_ellipsis(&preview, text_width.saturating_sub(marker_width));
        let style = if follow_up.error.is_some() {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let padding = usize::from(width).saturating_sub(
            usize::from(marker_width)
                + UnicodeWidthStr::width(text.as_str())
                + usize::from(label_width),
        );
        let mut line = Line::from(vec![Span::styled(marker, style), Span::styled(text, style)]);
        if show_label {
            line.push_span(Span::styled(
                format!("{}{label}", " ".repeat(padding)),
                style,
            ));
        }
        lines.push(line);
        if let Some(error) = &follow_up.error {
            lines.push(Line::from(Span::styled(
                truncate_with_ellipsis(&format!("  {error}"), width),
                Style::default().fg(Color::Red),
            )));
        }
    }
    lines
}

fn draw_footer(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    working_dir: &Path,
    thread: Option<&HarnessThread>,
    harness_name: &str,
) {
    let separator = Style::default().fg(Color::DarkGray);
    let value = Style::default().fg(Color::White);
    let thread_name = thread
        .and_then(|thread| thread.name.as_deref())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            thread.and_then(|thread| {
                (!thread.preview.trim().is_empty()).then_some(thread.preview.as_str())
            })
        })
        .unwrap_or("New thread");

    let thread_name = thread_name.to_owned();
    let details = harness_footer(thread, harness_name);
    let details_width = details.len().saturating_add(1).min(usize::from(area.width)) as u16;
    let footer = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(details_width), Constraint::Min(0)])
        .split(area);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(details, value),
        ])),
        footer[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" · ", separator),
            Span::styled(display_path(working_dir), value),
            Span::styled(" · ", separator),
            Span::styled(thread_name, value),
        ])),
        footer[1],
    );
}

fn harness_footer(thread: Option<&HarnessThread>, harness_name: &str) -> String {
    let model = thread.map_or("unknown", |thread| thread.model.as_str());
    let reasoning_effort = thread.map_or("default", |thread| thread.reasoning_effort.as_str());
    format!("{harness_name} {model} {reasoning_effort}")
}

fn render_activity(activity: &AgentActivity, width: u16, show_full: bool) -> Vec<Line<'static>> {
    let action = activity_action(activity);
    let (label, input, output) = match &activity.kind {
        AgentActivityKind::CommandExecution {
            command,
            display_command,
            output,
            exit_code,
        } => {
            let mut output = output.clone().unwrap_or_default();
            if let Some(exit_code) = exit_code.filter(|code| *code != 0) {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&format!("Exit code: {exit_code}"));
            }
            // The adapter owns display formatting. Other backends can use the original.
            let input = display_command.as_ref().unwrap_or(command).clone();
            (action.to_owned(), input, output)
        }
        AgentActivityKind::FileChange { change } => {
            let description = match &change.kind {
                FileChangeKind::Renamed { to } => format!("{} to {to}", change.path),
                _ => change.path.clone(),
            };
            let heading = format!("{action} {description}");
            let mut lines = if show_full {
                render_full_input(&heading, action, width)
            } else {
                render_compact_input(&heading, action, width)
            };
            if !change.diff.is_empty() {
                let diff_lines = change
                    .diff
                    .lines()
                    .filter(|line| show_full || !line.starts_with("@@"))
                    .collect::<Vec<_>>();
                let hidden = if show_full {
                    0
                } else {
                    diff_lines.len().saturating_sub(3)
                };
                for diff_line in diff_lines
                    .iter()
                    .take(if show_full { usize::MAX } else { 3 })
                {
                    let style = diff_line_style(diff_line);
                    let rendered = if show_full {
                        wrap_with_indent(diff_line, width, ACTIVITY_INDENT, ACTIVITY_INDENT)
                    } else {
                        vec![truncate_with_ellipsis(diff_line, width.saturating_sub(2))]
                    };
                    lines.extend(rendered.into_iter().map(|line| {
                        Line::from(vec![
                            Span::styled(ACTIVITY_INDENT, Style::default()),
                            Span::styled(line, style),
                        ])
                    }));
                }
                if hidden > 0 {
                    let line_label = if hidden == 1 { "line" } else { "lines" };
                    lines.push(Line::from(vec![
                        Span::raw(ACTIVITY_INDENT),
                        Span::styled(
                            format!("+ {hidden} {line_label} (ctrl+t to expand)"),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]));
                }
            }
            return lines;
        }
        AgentActivityKind::ToolCall {
            name,
            input,
            output,
        } => (
            format!("{action} {name}"),
            format_activity_input(input, show_full),
            output.clone().unwrap_or_default(),
        ),
        AgentActivityKind::McpCall {
            server,
            tool,
            input,
            output,
        } => (
            format!("{action} MCP {server}.{tool}"),
            format_activity_input(input, show_full),
            output.clone().unwrap_or_default(),
        ),
    };
    let heading = if input.is_empty() {
        label.clone()
    } else {
        format!("{label} {input}")
    };
    let mut lines = if matches!(activity.kind, AgentActivityKind::CommandExecution { .. }) {
        render_command_input(&input, &label, width, show_full)
    } else if show_full {
        render_full_input(&heading, action, width)
    } else {
        render_compact_input(&heading, action, width)
    };

    if !output.is_empty() {
        let output_style = if show_full {
            Style::default()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let mut output_lines = Vec::new();
        for line in output.lines() {
            if show_full {
                output_lines.extend(wrap_with_indent(
                    line,
                    width,
                    ACTIVITY_INDENT,
                    ACTIVITY_INDENT,
                ));
            } else {
                output_lines.push(truncate_with_ellipsis(line, width.saturating_sub(2)));
            }
        }
        let hidden_line_count = if show_full {
            0
        } else {
            output_lines.len().saturating_sub(3)
        };
        if hidden_line_count > 0 {
            output_lines.truncate(3);
        }
        lines.extend(output_lines.into_iter().map(|line| {
            Line::from(vec![
                Span::styled(ACTIVITY_INDENT, output_style),
                Span::styled(line, output_style),
            ])
        }));
        if hidden_line_count > 0 {
            let line_label = if hidden_line_count == 1 {
                "line"
            } else {
                "lines"
            };
            lines.push(Line::from(vec![
                Span::styled(ACTIVITY_INDENT, output_style),
                Span::styled(
                    format!("+ {hidden_line_count} {line_label} (ctrl+t to expand)"),
                    output_style,
                ),
            ]));
        }
    }

    lines
}

fn diff_line_style(line: &str) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(Color::Rgb(163, 190, 140))
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(Color::Rgb(191, 97, 106))
    } else if line.starts_with("@@") {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default()
    }
}

fn activity_action(activity: &AgentActivity) -> &'static str {
    match &activity.kind {
        AgentActivityKind::CommandExecution { .. } => match activity.status {
            None => "Run",
            Some(ActivityStatus::Running) => "Running",
            Some(ActivityStatus::Completed) => "Ran",
            Some(ActivityStatus::Failed) => "Failed to run",
            Some(ActivityStatus::Denied) => "Denied request to run",
        },
        AgentActivityKind::FileChange { change } => match activity.status {
            None => "Edit",
            Some(ActivityStatus::Running) => "Editing",
            Some(ActivityStatus::Completed) => match &change.kind {
                FileChangeKind::Added => "Added",
                FileChangeKind::Modified => "Edited",
                FileChangeKind::Deleted => "Deleted",
                FileChangeKind::Renamed { .. } => "Renamed",
            },
            Some(ActivityStatus::Failed) => "Failed to edit",
            Some(ActivityStatus::Denied) => "Denied request to edit",
        },
        AgentActivityKind::ToolCall { .. } | AgentActivityKind::McpCall { .. } => {
            match activity.status {
                None => "Call",
                Some(ActivityStatus::Running) => "Calling",
                Some(ActivityStatus::Completed) => "Called",
                Some(ActivityStatus::Failed) => "Failed to call",
                Some(ActivityStatus::Denied) => "Denied request to call",
            }
        }
    }
}

fn format_activity_input(input: &serde_json::Value, show_full: bool) -> String {
    if show_full {
        serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string())
    } else {
        input.to_string()
    }
}

fn activity_input_line(input: &str, prefix: &str) -> Line<'static> {
    let Some(content) = input.strip_prefix(prefix) else {
        return Line::raw(input.to_owned());
    };
    Line::from(vec![
        Span::styled(
            prefix.to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(content.to_owned()),
    ])
}

fn render_compact_input(input: &str, prefix: &str, width: u16) -> Vec<Line<'static>> {
    render_compact_styled_input(&activity_input_line(input, prefix), width, false)
}

fn render_compact_styled_input(
    input: &Line<'_>,
    width: u16,
    has_more_lines: bool,
) -> Vec<Line<'static>> {
    let available_width = width.saturating_sub(2);
    let text = input.to_string();
    let truncated = has_more_lines || input.width() > usize::from(available_width);
    let visible = if has_more_lines {
        ellipsis_line(&text, available_width)
    } else {
        truncate_with_ellipsis(&text, available_width)
    };
    let ellipsis_length = if truncated {
        usize::from(available_width.min(3))
    } else {
        0
    };
    let content_length = visible.len() - ellipsis_length;
    let mut remaining = content_length;
    let mut spans = vec![Span::raw(ACTIVITY_INDENT)];
    for span in &input.spans {
        let length = remaining.min(span.content.len());
        if length > 0 {
            spans.push(Span::styled(
                span.content[..length].to_owned(),
                input.style.patch(span.style),
            ));
            remaining -= length;
        }
        if remaining == 0 {
            break;
        }
    }
    if truncated {
        spans.push(Span::raw(visible[content_length..].to_owned()));
    }
    vec![Line::from(spans)]
}

fn render_command_input(
    command: &str,
    prefix: &str,
    width: u16,
    show_full: bool,
) -> Vec<Line<'static>> {
    let mut source_lines = highlight_shell(command);
    if source_lines.is_empty() {
        source_lines.push(Line::default());
    }
    let separator = if command.is_empty() { "" } else { " " };
    source_lines[0].spans.insert(
        0,
        Span::styled(
            format!("{prefix}{separator}"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    );

    if !show_full {
        return render_compact_styled_input(&source_lines[0], width, source_lines.len() > 1);
    }
    source_lines
        .iter()
        .enumerate()
        .flat_map(|(index, line)| {
            wrap_styled_line(line, width, index == 0, (ACTIVITY_INDENT, Style::default()))
        })
        .collect()
}

fn highlight_shell(command: &str) -> Vec<Line<'static>> {
    static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
    static THEMES: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

    let syntax = SYNTAXES
        .find_syntax_by_token("sh")
        .unwrap_or_else(|| SYNTAXES.find_syntax_plain_text());
    let mut highlighter = HighlightLines::new(syntax, &THEMES.themes["base16-ocean.dark"]);
    command
        .split_inclusive('\n')
        .map(|line| match highlighter.highlight_line(line, &SYNTAXES) {
            Ok(tokens) => Line::from(
                tokens
                    .into_iter()
                    .map(|(syntax_style, text)| {
                        let color = syntax_style.foreground;
                        let mut style = Style::default().fg(Color::Rgb(color.r, color.g, color.b));
                        for (font_style, modifier) in [
                            (FontStyle::BOLD, Modifier::BOLD),
                            (FontStyle::ITALIC, Modifier::ITALIC),
                            (FontStyle::UNDERLINE, Modifier::UNDERLINED),
                        ] {
                            if syntax_style.font_style.contains(font_style) {
                                style = style.add_modifier(modifier);
                            }
                        }
                        Span::styled(text.trim_end_matches(['\r', '\n']).to_owned(), style)
                    })
                    .collect::<Vec<_>>(),
            ),
            Err(_) => Line::raw(line.trim_end_matches(['\r', '\n']).to_owned()),
        })
        .collect()
}

fn render_full_input(input: &str, prefix: &str, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, input_line) in input.lines().enumerate() {
        let source = if index == 0 {
            activity_input_line(input_line, prefix)
        } else {
            Line::raw(input_line.to_owned())
        };
        lines.extend(wrap_styled_line(
            &source,
            width,
            index == 0,
            (ACTIVITY_INDENT, Style::default()),
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        apply_run_event, conversation_ui, dispatch, key, mouse_scroll, primary_text,
    };
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_app::conversation::{PendingFollowUp, TranscriptEntry};
    use t2code_harness::{
        ApprovalRequest, HarnessError, RunEvent, RunHandle, RunOutcome, test_support::TestHarness,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn command_activity(command: &str) -> AgentActivity {
        AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::CommandExecution {
                command: command.to_owned(),
                display_command: None,
                output: None,
                exit_code: Some(0),
            },
        }
    }

    #[test]
    fn adapter_display_text_controls_command_rendering() {
        let command = "/bin/zsh -lc 'printf \"hello world\"'";
        let display = "printf \"hello world\"";
        let activity = AgentActivity {
            status: Some(ActivityStatus::Completed),
            kind: AgentActivityKind::CommandExecution {
                command: command.to_owned(),
                display_command: Some(display.to_owned()),
                output: None,
                exit_code: Some(0),
            },
        };
        for show_full in [false, true] {
            assert_eq!(
                render_activity(&activity, 24, show_full),
                render_activity(&command_activity(display), 24, show_full)
            );
        }
    }

    #[test]
    fn shell_wrappers_stay_visible_without_an_adapter_display_override() {
        let command = "/bin/zsh -lc 'echo hello'";
        for show_full in [false, true] {
            let lines = render_activity(&command_activity(command), 80, show_full);
            assert_eq!(lines[0].to_string(), format!("  Ran {command}"));
        }
    }

    #[test]
    fn commands_have_shell_syntax_colors_and_a_bold_action() {
        let command = "printf '%s' \"$HOME\" | cat";
        let lines = render_activity(&command_activity(command), 80, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), format!("  Ran {command}"));
        assert_eq!(lines[0].spans[0].content, "  ");
        assert_eq!(lines[0].spans[0].style, Style::default());
        assert_eq!(lines[0].spans[1].content, "Ran ");
        assert_eq!(
            lines[0].spans[1].style,
            Style::default().add_modifier(Modifier::BOLD)
        );

        let colors = lines[0].spans[2..]
            .iter()
            .filter_map(|span| span.style.fg)
            .collect::<std::collections::HashSet<_>>();
        assert!(colors.len() > 1);
        assert!(lines[0].spans.iter().all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn commands_and_markdown_code_use_the_default_theme() {
        let command = "printf 'hello'";
        let activity = render_activity(&command_activity(command), 80, false);
        let markdown =
            crate::markdown::render(&format!("```sh\n{command}\n```"), 80, Style::default());
        for lines in [activity, markdown] {
            let string = lines
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("hello"))
                .unwrap();
            assert_eq!(string.style.fg, Some(Color::Rgb(163, 190, 140)));
            assert!(
                lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .all(|span| { matches!(span.style.bg, None | Some(Color::Reset)) })
            );
        }
    }

    #[test]
    fn compact_command_highlighting_survives_truncation() {
        let command = "printf 'hello' && echo a-very-long-argument-that-does-not-fit";
        let lines = render_activity(&command_activity(command), 40, false);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].to_string().ends_with("..."));
        assert!(lines[0].width() <= 40);
        assert!(lines[0].spans.iter().any(|span| {
            span.content.contains("hello") && matches!(span.style.fg, Some(Color::Rgb(..)))
        }));
        assert_eq!(lines[0].spans.last().unwrap().content, "...");
        assert_eq!(lines[0].spans.last().unwrap().style, Style::default());
    }

    #[test]
    fn full_commands_keep_colors_across_wrapped_lines() {
        let command = "printf 'first second third fourth fifth sixth seventh'";
        let lines = render_activity(&command_activity(command), 30, true);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width() <= 30));
        assert!(lines[1..].iter().all(|line| line.spans[0].content == "  "));
        assert!(lines[1..].iter().all(|line| {
            line.spans[1..]
                .iter()
                .all(|span| matches!(span.style.fg, Some(Color::Rgb(..))))
        }));
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>().join(" "),
            format!("Ran {command}")
        );
    }

    #[test]
    fn multiline_commands_expand_without_losing_their_text() {
        let command = "printf '%s' \"first\nsecond\"\necho done";
        let activity = command_activity(command);
        let compact = render_activity(&activity, 80, false);
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0].to_string(), "  Ran printf '%s' \"first...");

        let full = render_activity(&activity, 80, true);
        assert_eq!(
            full.iter().map(Line::to_string).collect::<Vec<_>>(),
            ["  Ran printf '%s' \"first", "  second\"", "  echo done"]
        );
        let quoted = full[0]
            .spans
            .iter()
            .find(|span| span.content.contains("first"))
            .unwrap();
        assert_eq!(full[1].spans[1].style, quoted.style);
    }

    #[test]
    fn command_truncation_handles_unicode_and_narrow_terminals() {
        let activity = command_activity("echo '你好🙂 world'");
        for width in 0..45 {
            let lines = render_activity(&activity, width, false);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].width() <= usize::from(width.max(2)));
        }
    }

    #[test]
    fn footer_uses_a_grey_dot_between_white_values() {
        use ratatui::{Terminal, backend::TestBackend};

        let working_dir = Path::new("workspace").join("t2code");
        let thread = HarnessThread {
            id: "thread-1".to_owned(),
            name: Some("New thread".to_owned()),
            preview: String::new(),
            working_dir: None,
            model: "gpt-6.1-sol".to_owned(),
            reasoning_effort: "xhigh".to_owned(),
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| draw_footer(frame, frame.area(), &working_dir, Some(&thread), "Codex"))
            .unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            text.starts_with(" Codex gpt-6.1-sol xhigh · workspace/t2code · New thread"),
            "footer text: {text:?}"
        );

        let separator_x = " Codex gpt-6.1-sol xhigh".len() as u16;
        assert_eq!(
            terminal.backend().buffer()[(separator_x + 1, 0)].symbol(),
            "·"
        );
        assert_eq!(
            terminal.backend().buffer()[(separator_x + 1, 0)].fg,
            Color::DarkGray
        );
        assert_eq!(
            terminal.backend().buffer()[(separator_x + 3, 0)].fg,
            Color::White
        );
    }

    #[test]
    fn footer_shortens_home_directory() {
        use ratatui::{Terminal, backend::TestBackend};

        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let working_dir = std::path::PathBuf::from(home).join("projects/t2code");
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| draw_footer(frame, frame.area(), &working_dir, None, "Codex"))
            .unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(" · ~/projects/t2code · New thread"));
    }

    #[tokio::test]
    async fn mouse_wheel_scrolls_conversation_history() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();

        dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollUp), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 3);

        dispatch(&mut ui, mouse_scroll(MouseEventKind::ScrollDown), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 0);
    }

    #[tokio::test]
    async fn up_and_down_navigate_prompt_history_and_restore_the_draft() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let session = ui
            .app
            .conversation
            .focused_session_mut()
            .expect("thread is open");
        session.transcript.extend([
            TranscriptEntry {
                id: "user-1".to_owned(),
                content: TranscriptContent::User {
                    text: "first prompt".to_owned(),
                },
            },
            TranscriptEntry {
                id: "user-2".to_owned(),
                content: TranscriptContent::User {
                    text: "second prompt".to_owned(),
                },
            },
        ]);
        ui.conversation.input.insert_str("unfinished draft");

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["second prompt"]);

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["first prompt"]);

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["second prompt"]);

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["unfinished draft"]);
    }

    #[tokio::test]
    async fn up_moves_within_a_multiline_draft_before_recalling_history() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "user-1".to_owned(),
                content: TranscriptContent::User {
                    text: "previous prompt".to_owned(),
                },
            });
        ui.conversation.input.insert_str("draft line one");
        ui.conversation.input.insert_newline();
        ui.conversation.input.insert_str("draft line two");

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;

        assert_eq!(
            ui.conversation.input.lines(),
            &["draft line one", "draft line two"]
        );
        assert_eq!(ui.conversation.input.cursor().0, 0);
    }

    #[tokio::test]
    async fn ctrl_t_toggles_full_activity_details_without_changing_the_prompt() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("draft");
        let toggle = Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));

        dispatch(&mut ui, toggle.clone(), &harness).await;
        assert!(ui.conversation.full_activity_details);
        assert_eq!(ui.conversation.input.lines(), &["draft"]);

        dispatch(&mut ui, toggle, &harness).await;
        assert!(!ui.conversation.full_activity_details);
        assert_eq!(ui.conversation.input.lines(), &["draft"]);
    }

    #[tokio::test]
    async fn approval_input_blocks_the_composer_and_sends_the_selected_decision() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, receiver) = mpsc::channel(1);
        let (approvals, mut responses) = mpsc::channel(1);
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));

        for (id, answer, decision) in [
            ("allow", 'y', ApprovalDecision::Allow),
            ("deny", 'n', ApprovalDecision::Deny),
        ] {
            ui.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
                id: id.to_owned(),
                description: "cargo test".to_owned(),
            })));
            dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            dispatch(&mut ui, Event::Paste("ignored".to_owned()), &harness).await;
            dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
            assert_eq!(ui.conversation.history_scroll, 5);
            dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
            assert_eq!(ui.conversation.history_scroll, 0);
            assert_eq!(ui.conversation.input.lines(), &[""]);
            assert_eq!(
                ui.app
                    .conversation
                    .focused_session()
                    .expect("thread is open")
                    .approvals
                    .len(),
                1
            );

            dispatch(&mut ui, key(KeyCode::Char(answer)), &harness).await;
            let response = responses.try_recv().unwrap();
            assert_eq!(response.id, id);
            assert!(matches!(
                (response.decision, decision),
                (ApprovalDecision::Allow, ApprovalDecision::Allow)
                    | (ApprovalDecision::Deny, ApprovalDecision::Deny)
            ));
            assert!(
                ui.app
                    .conversation
                    .focused_session()
                    .expect("thread is open")
                    .approvals
                    .is_empty()
            );
            assert_eq!(ui.screen, Screen::Conversation);
        }

        dispatch(&mut ui, Event::Paste("next prompt".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["next prompt"]);
        assert!(harness.started_threads.lock().unwrap().is_empty());
    }

    #[test]
    fn run_status_appears_above_composer_and_errors_are_red() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        apply_run_event(
            &mut ui,
            RunEvent::Status(t2code_harness::AgentStatus::Working),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let status_y = 10 - 1 - 3 - 1;
        let status_text = (0..80)
            .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
            .collect::<String>();
        assert!(status_text.starts_with("⠋ Working"));
        assert_eq!(terminal.backend().buffer()[(0, status_y)].fg, Color::Cyan);
        assert!(
            !ui.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .iter()
                .any(|entry| primary_text(entry) == "Working")
        );

        apply_run_event(&mut ui, RunEvent::Diagnostic("Codex failed".to_owned()));
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let status_text = (0..80)
            .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
            .collect::<String>();
        assert!(status_text.starts_with("Codex failed"));
        assert_eq!(terminal.backend().buffer()[(0, status_y)].fg, Color::Red);

        apply_run_event(
            &mut ui,
            RunEvent::Finished(RunOutcome::Failed(HarnessError::ThreadBusy)),
        );
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let status_text = (0..80)
            .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
            .collect::<String>();
        assert_eq!(
            status_text.trim_end(),
            "This conversation already has a run in progress."
        );
        assert_eq!(terminal.backend().buffer()[(0, status_y)].fg, Color::Red);
    }

    #[test]
    fn waiting_run_status_does_not_show_a_spinner() {
        let mut ui = conversation_ui();
        apply_run_event(
            &mut ui,
            RunEvent::Status(t2code_harness::AgentStatus::WaitingForApproval),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let status_y = 10 - 1 - 3 - 1;
        let status_text = (0..80)
            .map(|x| terminal.backend().buffer()[(x, status_y)].symbol())
            .collect::<String>();
        assert!(status_text.starts_with("Waiting for approval"));
    }

    #[test]
    fn wrapped_transcript_continuations_indent_under_the_marker() {
        let mut ui = conversation_ui();
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "message-1".to_owned(),
                content: TranscriptContent::Assistant {
                    text: "I traced Ghostty. named".to_owned(),
                },
            });
        let mut terminal = Terminal::new(TestBackend::new(13, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let row_text = |row| {
            (0..13)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert_eq!(row_text(0), "• I traced");
        assert_eq!(row_text(1), "  Ghostty.");
        assert_eq!(row_text(2), "  named");
    }

    #[test]
    fn command_output_is_compact_and_grey_by_default() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        ui.app.conversation.focused_session_mut().expect("thread is open").transcript.push(TranscriptEntry {
            id: "tool-1".to_owned(),
            content: TranscriptContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "command --a-very-long-argument-that-does-not-wrap".to_owned(),
                    display_command: None,
                    output: Some(
                        "first output line\nsecond output line\nthird output line\nfourth output line"
                            .to_owned(),
                    ),
                    exit_code: Some(0),
                },
            }),
        });
        let mut terminal = Terminal::new(TestBackend::new(30, 14)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let row_text = |row| {
            (0..30)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert!(row_text(0).starts_with("  Ran command"));
        assert!(row_text(0).ends_with("..."));
        assert!(row_text(1).contains("first output line"));
        assert!(row_text(2).contains("second output line"));
        assert_eq!(row_text(3), "  third output line");
        assert_eq!(row_text(4), "  + 1 line (ctrl+t to expand)");
        assert_eq!(terminal.backend().buffer()[(2, 1)].fg, Color::DarkGray);
    }

    #[test]
    fn full_command_activity_shows_all_text_in_the_default_foreground() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        ui.conversation.full_activity_details = true;
        ui.app.conversation.focused_session_mut().expect("thread is open").transcript.push(TranscriptEntry {
            id: "tool-1".to_owned(),
            content: TranscriptContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::CommandExecution {
                    command: "command --a-very-long-argument-that-wraps-when-full".to_owned(),
                    display_command: None,
                    output: Some(
                        "first output line\nsecond output line\nthird output line\nfourth output line"
                            .to_owned(),
                    ),
                    exit_code: Some(0),
                },
            }),
        });
        let mut terminal = Terminal::new(TestBackend::new(30, 16)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let rows = (0..16)
            .map(|y| {
                (0..30)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();

        assert!(rows.iter().any(|row| row.contains("fourth output line")));
        let first_output_row = rows
            .iter()
            .position(|row| row.contains("first output line"))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(2, first_output_row as u16)].fg,
            Color::Reset
        );
    }

    #[test]
    fn file_changes_render_separately_and_update_in_place() {
        let mut ui = conversation_ui();
        let mut paths = ["src/main.rs", "src/lib.rs"];
        for status in [ActivityStatus::Running, ActivityStatus::Completed] {
            for path in paths {
                apply_run_event(
                    &mut ui,
                    RunEvent::Activity {
                        item_id: format!("patch-1:file:{path}"),
                        activity: AgentActivity {
                            status: Some(status),
                            kind: AgentActivityKind::FileChange {
                                change: t2code_harness::FileChange {
                                    path: path.to_owned(),
                                    kind: FileChangeKind::Modified,
                                    diff: "@@ -1 +1 @@\n-old\n+new".to_owned(),
                                },
                            },
                        },
                    },
                );
            }
            paths.reverse();
        }
        let session = ui
            .app
            .conversation
            .focused_session()
            .expect("thread is open");
        assert_eq!(session.transcript.len(), 2);
        assert_eq!(primary_text(&session.transcript[0]), "src/main.rs");
        assert_eq!(primary_text(&session.transcript[1]), "src/lib.rs");
        let mut terminal = Terminal::new(TestBackend::new(50, 20)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 0)].symbol(), " ");
        assert_eq!(terminal.backend().buffer()[(1, 0)].symbol(), " ");
        assert_eq!(terminal.backend().buffer()[(2, 0)].symbol(), "E");
        let text = |terminal: &Terminal<TestBackend>| {
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };

        assert!(!text(&terminal).contains("Edited files"));
        assert!(!text(&terminal).contains("Editing"));
        assert!(text(&terminal).contains("Edited src/main.rs"));
        assert!(text(&terminal).contains("Edited src/lib.rs"));
        assert!(!text(&terminal).contains("@@ -1 +1 @@"));

        ui.conversation.full_activity_details = true;
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        assert!(text(&terminal).contains("Edited src/main.rs"));
        assert!(text(&terminal).contains("Edited src/lib.rs"));
        assert_eq!(text(&terminal).matches("@@ -1 +1 @@").count(), 2);
        assert_eq!(text(&terminal).matches("+new").count(), 2);
    }

    #[test]
    fn file_change_headings_preserve_kind_and_status() {
        for (kind, completed) in [
            (FileChangeKind::Added, "Added src/file.rs"),
            (FileChangeKind::Modified, "Edited src/file.rs"),
            (FileChangeKind::Deleted, "Deleted src/file.rs"),
            (
                FileChangeKind::Renamed {
                    to: "src/renamed.rs".to_owned(),
                },
                "Renamed src/file.rs to src/renamed.rs",
            ),
        ] {
            let activity = AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::FileChange {
                    change: t2code_harness::FileChange {
                        path: "src/file.rs".to_owned(),
                        kind,
                        diff: String::new(),
                    },
                },
            };
            for show_full in [false, true] {
                let lines = render_activity(&activity, 80, show_full);
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0].to_string(), format!("  {completed}"));
            }
        }
        for (status, expected) in [
            (None, "Edit"),
            (Some(ActivityStatus::Running), "Editing"),
            (Some(ActivityStatus::Failed), "Failed to edit"),
            (Some(ActivityStatus::Denied), "Denied request to edit"),
        ] {
            let activity = AgentActivity {
                status,
                kind: AgentActivityKind::FileChange {
                    change: t2code_harness::FileChange {
                        path: "src/main.rs".to_owned(),
                        kind: FileChangeKind::Modified,
                        diff: String::new(),
                    },
                },
            };
            assert_eq!(
                render_activity(&activity, 80, false)[0].to_string(),
                format!("  {expected} src/main.rs")
            );
        }
    }

    #[test]
    fn mcp_calls_are_rendered_as_mcp_activities() {
        let mut ui = conversation_ui();
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "mcp-call-1".to_owned(),
                content: TranscriptContent::Activity(AgentActivity {
                    status: Some(ActivityStatus::Completed),
                    kind: AgentActivityKind::McpCall {
                        server: "docs".to_owned(),
                        tool: "search".to_owned(),
                        input: serde_json::json!({"query": "rust enum"}),
                        output: Some("Found two useful pages".to_owned()),
                    },
                }),
            });
        let mut terminal = Terminal::new(TestBackend::new(50, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(text.contains("Called MCP docs.search"));
        assert!(text.contains("Found two useful pages"));
    }

    #[test]
    fn conversation_footer_shows_thread_and_model_metadata() {
        let mut ui = conversation_ui();
        let thread_working_dir = std::path::PathBuf::from("workspace/thread");
        let thread = ui
            .app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .current_thread
            .as_mut()
            .unwrap();
        thread.working_dir = Some(thread_working_dir.clone());
        thread.model = "gpt-6.1-sol".to_owned();
        thread.reasoning_effort = "xhigh".to_owned();
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(&thread_working_dir.display().to_string()));
        assert!(text.contains(" · Test thread"));
        assert!(text.contains("Test gpt-6.1-sol xhigh"));

        let thread = ui
            .app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .current_thread
            .as_mut()
            .unwrap();
        thread.name = None;
        thread.preview.clear();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(" · New thread"));
    }

    #[test]
    fn renders_small_terminals_and_approval_details_without_a_real_terminal() {
        let mut ui = conversation_ui();
        apply_run_event(
            &mut ui,
            RunEvent::ApprovalRequired(ApprovalRequest {
                id: "approval-1".to_owned(),
                description: "cargo test".to_owned(),
            }),
        );
        for (width, height) in [(1, 1), (20, 8), (100, 28)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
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

    #[tokio::test]
    async fn prompt_is_not_underlined_and_enter_keys_have_the_requested_actions() {
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("plain prompt");
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::UNDERLINED))
        );

        let harness = TestHarness::default();
        dispatch(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            &harness,
        )
        .await;
        assert_eq!(ui.conversation.input.lines(), &["plain prompt", ""]);
        assert!(harness.started_threads.lock().unwrap().is_empty());

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert_eq!(
            primary_text(
                &ui.app
                    .conversation
                    .focused_session()
                    .expect("thread is open")
                    .transcript[0]
            ),
            "plain prompt"
        );
        assert_eq!(&*harness.started_threads.lock().unwrap(), &["thread-1"]);
    }

    #[test]
    fn long_prompt_lines_wrap_and_expand_the_composer() {
        let mut ui = conversation_ui();
        let prompt = "1234567890123456789012345";
        ui.conversation.input.insert_str(prompt);
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let rows = (0..10)
            .map(|y| {
                (0..20)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();

        assert!(rows.iter().any(|row| row == "› 123456789012345678"));
        assert!(rows.iter().any(|row| row == "  9012345"));
        assert_eq!(ui.conversation.input.lines(), &[prompt]);
    }

    #[test]
    fn word_wrapped_prompt_rows_remain_visible() {
        let mut ui = conversation_ui();
        ui.conversation
            .input
            .insert_str("1234567890 1234567890 1234567890");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let rows = (0..10)
            .map(|y| {
                (0..20)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();

        assert_eq!(
            rows.iter().filter(|row| row.contains("1234567890")).count(),
            3
        );
    }

    #[test]
    fn idle_composer_has_no_placeholder_or_footer() {
        let ui = conversation_ui();
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(!text.contains("Ask Codex to do anything"));
        assert!(!text.contains("enter send"));
        assert!(!text.contains("shift+enter"));
        assert!(!text.contains("ctrl+c quit"));
        assert!(!text.contains("Tab"));
        assert!(!text.contains("queue"));
        assert!(!text.contains("shortcuts"));

        let row_text = |row| {
            (0..100)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        assert!(row_text(16).is_empty(), "row 16: {:?}", row_text(16));
        assert!(
            row_text(17).starts_with("›"),
            "row 17: {:?}, row 18: {:?}, row 19: {:?}",
            row_text(17),
            row_text(18),
            row_text(19)
        );
        assert!(row_text(18).is_empty(), "row 18: {:?}", row_text(18));
    }

    #[test]
    fn active_run_composer_has_no_footer_hints() {
        let mut ui = conversation_ui();
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();

        let (events, receiver) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, _follow_up_requests) = mpsc::channel(1);
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            receiver,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));
        drop(events);

        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(!text.contains("esc interrupt"));
        assert!(!text.contains("ctrl+c quit"));
        assert!(!text.contains("shift+enter"));
        assert!(!text.contains("allow"));
        assert!(!text.contains("deny"));
    }

    #[test]
    fn transcript_marks_every_user_line_without_changing_the_background() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .transcript = vec![
            TranscriptEntry {
                id: "user".to_owned(),
                content: TranscriptContent::User {
                    text: "inspect the project carefully\n\nkeep errors".to_owned(),
                },
            },
            TranscriptEntry {
                id: "assistant".to_owned(),
                content: TranscriptContent::Assistant {
                    text: "I will inspect it.".to_owned(),
                },
            },
        ];
        let mut terminal = Terminal::new(TestBackend::new(22, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let row_text = |y| {
            (0..22)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert_eq!(row_text(0), "▎ inspect the project");
        assert_eq!(row_text(1), "▎ carefully");
        assert_eq!(row_text(2), "▎");
        assert_eq!(row_text(3), "▎ keep errors");
        assert!(row_text(4).is_empty());
        assert_eq!(row_text(5), "• I will inspect it.");
        assert_eq!(buffer[(0, 5)].fg, Color::White);
        for y in 0..4 {
            assert_eq!(buffer[(0, y)].fg, Color::Cyan);
            for x in 0..22 {
                assert_eq!(buffer[(x, y)].bg, Color::Reset);
            }
        }
        for y in [0, 1, 3] {
            assert_eq!(buffer[(2, y)].fg, Color::Reset);
            assert!(buffer[(2, y)].modifier.contains(Modifier::BOLD));
        }
    }

    #[tokio::test]
    async fn submitting_during_an_active_run_keeps_the_draft_and_scroll_position() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        assert!(ui.app.submit_prompt("first".to_owned(), &harness).await);
        ui.conversation.input.insert_str("next prompt");
        ui.conversation.history_scroll = 5;

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["next prompt"]);
        assert_eq!(ui.conversation.history_scroll, 5);
        assert_eq!(&*harness.started_prompts.lock().unwrap(), &["first"]);
    }

    #[tokio::test]
    async fn enter_sends_the_active_run_composer_as_a_follow_up() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, event_rx) = mpsc::channel(1);
        let (approvals, _) = mpsc::channel(1);
        let (follow_ups, mut requests) = mpsc::channel(1);
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .active_run = Some(RunHandle::new(
            event_rx,
            CancellationToken::new(),
            approvals,
            follow_ups,
        ));
        let backend = tokio::spawn(async move {
            let request = requests.recv().await.unwrap();
            assert_eq!(request.text, "please check this");
            request.id
        });
        ui.conversation.input.insert_str("please check this");

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        let id = backend.await.unwrap();
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert!(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
        assert_eq!(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups
                .len(),
            1
        );
        let lines = pending_follow_up_lines(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open"),
            60,
        );
        assert_eq!(lines.len(), 1);
        let row = lines[0].to_string();
        assert!(row.starts_with("› please check this"));
        assert!(row.ends_with("(Follow-up)"));
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 60);
        apply_run_event(
            &mut ui,
            RunEvent::FollowUpAccepted {
                id,
                text: "please check this".to_owned(),
            },
        );
        assert_eq!(
            primary_text(
                &ui.app
                    .conversation
                    .focused_session()
                    .expect("thread is open")
                    .transcript[0]
            ),
            "please check this"
        );
        assert!(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups
                .is_empty()
        );
        assert!(harness.started_prompts.lock().unwrap().is_empty());
    }

    #[test]
    fn rejected_follow_up_stays_visible_above_the_composer() {
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("another draft");
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .pending_follow_ups
            .push(PendingFollowUp {
                id: "follow-up-1".to_owned(),
                text: "please check this".to_owned(),
                error: Some("turn already completed".to_owned()),
            });

        apply_run_event(
            &mut ui,
            RunEvent::FollowUpRejected {
                id: "follow-up-1".to_owned(),
                error: HarnessError::Other("turn already completed".to_owned()),
            },
        );

        assert_eq!(ui.conversation.input.lines(), &["another draft"]);
        let lines = pending_follow_up_lines(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open"),
            60,
        );
        assert_eq!(lines.len(), 2);
        let row = lines[0].to_string();
        assert!(row.starts_with("› please check this"));
        assert!(row.ends_with("(Send failed)"));
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 60);
        assert_eq!(lines[1].to_string(), "  turn already completed");
    }

    #[test]
    fn rejected_follow_up_returns_to_an_empty_composer() {
        let mut ui = conversation_ui();
        ui.app
            .conversation
            .focused_session_mut()
            .expect("thread is open")
            .pending_follow_ups
            .push(PendingFollowUp {
                id: "follow-up-1".to_owned(),
                text: "please check this".to_owned(),
                error: None,
            });

        apply_run_event(
            &mut ui,
            RunEvent::FollowUpRejected {
                id: "follow-up-1".to_owned(),
                error: HarnessError::Other("turn already completed".to_owned()),
            },
        );

        assert_eq!(ui.conversation.input.lines(), &["please check this"]);
        assert!(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .pending_follow_ups
                .is_empty()
        );
        assert!(matches!(
            ui.app
                .conversation
                .focused_session()
                .expect("thread is open")
                .status,
            Some(t2code_harness::AgentStatus::Error(_))
        ));
    }
}
