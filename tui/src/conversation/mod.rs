use std::{collections::HashMap, path::Path, rc::Rc};

use crossterm::event::{Event, KeyCode};
use ratatui::{
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
};
use ratatui_image::{Image, protocol::Protocol};
use ratatui_textarea::{CursorMove, TextArea};
use rusty_money::{LocalFormat, Money, iso};
use t2code_app::conversation::{SessionId, ThreadSession, TranscriptContent};
use t2code_harness::{
    AgentStatus, ContextUsage, HarnessThread, ModelSettings, PromptImage, TranscriptMessageId,
    UNTITLED_THREAD_TITLE,
};
use unicode_width::UnicodeWidthStr;

mod activity;
mod approval;
mod commands;
mod elicitation;
mod input;
pub(crate) use input::image_preview;

use self::activity::render_activity;
use self::approval::ApprovalPrompt;
use self::elicitation::{
    ELICITATION_MARKER_COLOR, ElicitationCommand, ElicitationPrompt, ElicitationState,
};
use self::input::prompt_editor;
pub(crate) use self::input::{ApprovalOverlay, ElicitationOverlay};
pub(super) use self::input::{ClipboardImageLoader, load_clipboard_image};
use super::keys::{self, Binding, Key};
use super::overlay::{Outcome, Overlay, OverlayContext};
use super::wrapping::{display_path, truncate_with_ellipsis, wrap_with_indent};

pub(super) struct ConversationLocation<'a> {
    pub working_dir: &'a Path,
    pub in_worktree: bool,
}

pub(super) struct PendingImage {
    pub(super) image: PromptImage,
    pub(super) preview: Option<Protocol>,
    pub(super) area: Option<Rect>,
}

pub(super) struct ConversationView {
    pub(super) input: TextArea<'static>,
    prompt_history: Vec<String>,
    prompt_history_index: Option<usize>,
    prompt_history_draft: Option<String>,
    input_area: Option<Rect>,
    pub(super) pending_images: Vec<PendingImage>,
    pub(super) sent_image_previews: HashMap<SessionId, HashMap<TranscriptMessageId, Vec<Protocol>>>,
    pub(super) history_scroll: usize,
    pub(super) full_activity_details: bool,
    pub(super) expanded_activity_groups: bool,
    pub(super) selection: super::selection::Selection,
    transcript_cache: TranscriptRenderCache,
    transcript_viewport: Option<(Rect, usize)>,
    hover_position: Option<(u16, u16)>,
    working_dir: std::path::PathBuf,
    pub(super) command_suggestion_selected: usize,
    pub(super) context_open: bool,
    elicitation: Option<ElicitationState>,
}

#[derive(Clone)]
struct RenderedEntry {
    entry: t2code_app::conversation::TranscriptEntry,
    lines: Vec<Line<'static>>,
    content_starts: Vec<usize>,
    source_ranges: Vec<Option<std::ops::Range<usize>>>,
    source_text: String,
}

struct RenderedTranscript {
    lines: Vec<Line<'static>>,
    content_starts: Vec<usize>,
    source_text: String,
    source_ranges: Vec<Option<std::ops::Range<usize>>>,
    entries: Vec<RenderedEntry>,
}

#[derive(Default)]
struct TranscriptRenderCache {
    key: Option<(u16, bool, bool)>,
    transcript_len: usize,
    extra_lines: usize,
    dirty: bool,
    lines: Rc<[Line<'static>]>,
    content_starts: Rc<[usize]>,
    source_text: Rc<str>,
    source_ranges: Rc<[Option<std::ops::Range<usize>>]>,
    entries: Vec<RenderedEntry>,
}

impl Default for ConversationView {
    fn default() -> Self {
        Self {
            input: prompt_editor(),
            prompt_history: Vec::new(),
            prompt_history_index: None,
            prompt_history_draft: None,
            input_area: None,
            pending_images: Vec::new(),
            sent_image_previews: HashMap::new(),
            history_scroll: 0,
            full_activity_details: false,
            expanded_activity_groups: false,
            selection: super::selection::Selection::default(),
            transcript_cache: TranscriptRenderCache::default(),
            transcript_viewport: None,
            hover_position: None,
            working_dir: std::path::PathBuf::from("."),
            command_suggestion_selected: 0,
            context_open: false,
            elicitation: None,
        }
    }
}

impl ConversationView {
    pub(super) fn restore_draft(&mut self, draft: &str) {
        self.input = prompt_editor();
        self.input.insert_str(draft);
    }

    fn sync_elicitation(
        &mut self,
        request: Option<&t2code_harness::ElicitationRequest>,
    ) -> Option<&mut ElicitationState> {
        match request {
            Some(request) => {
                if !self
                    .elicitation
                    .as_ref()
                    .is_some_and(|state| state.matches(request))
                {
                    self.elicitation = Some(ElicitationState::for_request(request));
                }
                self.elicitation.as_mut()
            }
            None => {
                self.elicitation = None;
                None
            }
        }
    }
    fn image_preview_height(&self) -> u16 {
        self.pending_images
            .iter()
            .filter_map(|item| item.preview.as_ref())
            .map(|preview| preview.size().height.saturating_add(2))
            .max()
            .unwrap_or_default()
    }

    pub(super) fn invalidate_transcript_cache(&mut self) {
        self.transcript_cache.dirty = true;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        conversation: &ThreadSession,
        session_id: SessionId,
        location: ConversationLocation<'_>,
        spinner_frame: usize,
        model_settings: &ModelSettings,
        model_display_name: Option<&str>,
    ) {
        self.working_dir = location.working_dir.to_path_buf();
        let approval = conversation
            .approvals
            .front()
            .map(|request| ApprovalPrompt::new(&request.description, frame.area().width));
        let request = conversation.elicitations.front();
        let frame_width = frame.area().width;
        let state = self.sync_elicitation(request);
        let elicitation = match (approval.as_ref(), request, state) {
            (None, Some(request), Some(state)) => {
                Some(ElicitationPrompt::new(request, state, frame_width))
            }
            _ => None,
        };
        let pending_lines = pending_steer_lines(conversation, frame.area().width);
        let pending_height = pending_lines.len().min(5) as u16;
        let command_input = self.input.lines().join("\n");
        let command_suggestions = commands::suggestions(&command_input).collect::<Vec<_>>();
        let suggestion_height = command_suggestions.len().min(5) as u16;
        let footer_height = 1;
        let max_composer_height = frame
            .area()
            .height
            .saturating_sub(pending_height + footer_height + 1);
        let composer_height = if let Some(approval) = &approval {
            approval.height().min(max_composer_height)
        } else if let Some(elicitation) = &elicitation {
            elicitation.height().min(max_composer_height)
        } else {
            let input_width = frame.area().width.saturating_sub(2);
            let input_height = wrapped_input_line_count(self.input.lines(), input_width)
                .min(usize::from(u16::MAX - 2)) as u16;
            input_height
                .saturating_add(self.image_preview_height())
                .saturating_add(2)
                .saturating_add(suggestion_height)
                .min(max_composer_height)
        };
        let areas = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(pending_height),
                Constraint::Length(composer_height),
                Constraint::Length(footer_height),
            ])
            .split(frame.area());

        self.draw_transcript(frame, areas[0], conversation, session_id, spinner_frame);
        if pending_height > 0 {
            frame.render_widget(
                Paragraph::new(pending_lines).wrap(Wrap { trim: false }),
                areas[1],
            );
        }
        let footer_marker;
        if let Some(approval) = &approval {
            approval.draw(frame, areas[2]);
            footer_marker = (
                Rect::new(
                    areas[2].x,
                    areas[2].bottom().saturating_sub(1),
                    2.min(areas[2].width),
                    areas[3]
                        .bottom()
                        .saturating_sub(areas[2].bottom().saturating_sub(1)),
                ),
                Color::Yellow,
            );
        } else if let Some(elicitation) = &elicitation {
            elicitation.draw(frame, areas[2]);
            let marker_y = areas[2].bottom().saturating_sub(1);
            footer_marker = (
                Rect::new(
                    areas[2].x,
                    marker_y,
                    2.min(areas[2].width),
                    areas[3].bottom().saturating_sub(marker_y),
                ),
                ELICITATION_MARKER_COLOR,
            );
        } else {
            let visible_suggestions = suggestion_height.min(areas[2].height.saturating_sub(2));
            if visible_suggestions > 0 {
                let items = command_suggestions
                    .iter()
                    .enumerate()
                    .take(usize::from(visible_suggestions))
                    .map(|(index, (command, description))| {
                        let description_color = if index == self.command_suggestion_selected {
                            Color::Gray
                        } else {
                            Color::DarkGray
                        };
                        ListItem::new(Line::from(vec![
                            Span::styled(command.name(), Style::default().fg(Color::Cyan)),
                            Span::styled(
                                format!("  {description}"),
                                Style::default().fg(description_color),
                            ),
                        ]))
                    })
                    .collect::<Vec<_>>();
                let selected = self
                    .command_suggestion_selected
                    .min(items.len().saturating_sub(1));
                frame.render_stateful_widget(
                    List::new(items)
                        .highlight_symbol("› ")
                        .highlight_style(Style::default().add_modifier(Modifier::BOLD)),
                    Rect::new(areas[2].x, areas[2].y, areas[2].width, visible_suggestions),
                    &mut ListState::default().with_selected(Some(selected)),
                );
            }
            let prompt_area = Rect::new(
                areas[2].x,
                areas[2].y.saturating_add(visible_suggestions),
                areas[2].width,
                areas[2].height.saturating_sub(visible_suggestions),
            );
            let input_area = prompt_area.inner(Margin {
                horizontal: 0,
                vertical: 1,
            });
            let preview_height = self
                .image_preview_height()
                .min(input_area.height.saturating_sub(1));
            for item in &mut self.pending_images {
                item.area = None;
            }
            if preview_height > 0 {
                let preview_indices = self
                    .pending_images
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| item.preview.as_ref().map(|_| index))
                    .collect::<Vec<_>>();
                let mut placed = Vec::with_capacity(preview_indices.len());
                draw_image_previews(
                    frame,
                    preview_indices
                        .iter()
                        .filter_map(|&index| self.pending_images[index].preview.as_ref()),
                    input_area.x.saturating_add(2),
                    input_area.y,
                    input_area.right(),
                    preview_height,
                    |preview_index, rect| {
                        placed.push((preview_indices[preview_index], rect));
                    },
                );
                for (index, rect) in placed {
                    self.pending_images[index].area = Some(rect);
                }
            }
            let editor_area = Rect::new(
                input_area.x.saturating_add(2),
                input_area.y.saturating_add(preview_height),
                input_area.width.saturating_sub(2),
                input_area.height.saturating_sub(preview_height),
            );
            if self.input_area.is_some_and(|area| area != editor_area) {
                let cursor = self.input.cursor();
                let text = self.input.lines().join("\n");
                self.input = prompt_editor();
                self.input.insert_str(&text);
                self.input
                    .move_cursor(CursorMove::Jump(cursor.0 as u16, cursor.1 as u16));
            }
            self.input_area = Some(editor_area);
            footer_marker = (
                Rect::new(
                    input_area.x,
                    input_area.y,
                    2.min(input_area.width),
                    areas[3].bottom().saturating_sub(input_area.y),
                ),
                Color::Cyan,
            );
            frame.render_widget(&self.input, editor_area);
        }
        draw_footer(
            frame,
            areas[3],
            location.working_dir,
            conversation.current_thread.as_ref(),
            location.in_worktree,
            model_settings,
            model_display_name,
        );
        let (area, color) = footer_marker;
        let marker_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
        let marker_lines = (0..area.height)
            .map(|_| Line::from(Span::styled("▎ ", marker_style)))
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(Text::from(marker_lines)), area);
    }

    fn draw_transcript(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        conversation: &ThreadSession,
        session_id: SessionId,
        spinner_frame: usize,
    ) {
        let empty_previews = HashMap::new();
        let image_previews = self
            .sent_image_previews
            .get(&session_id)
            .unwrap_or(&empty_previews);
        let key = (
            area.width,
            self.full_activity_details,
            self.expanded_activity_groups,
        );
        let live_status_line = conversation
            .status
            .as_ref()
            .filter(|status| !matches!(status, AgentStatus::WaitingForApproval))
            .map(|status| live_status_line(status, spinner_frame));
        let extra_lines = usize::from(live_status_line.is_some());
        let previous_max_scroll = self.transcript_viewport.map(|(area, _)| {
            self.transcript_cache
                .lines
                .len()
                .saturating_add(self.transcript_cache.extra_lines)
                .saturating_sub(usize::from(area.height))
        });
        if self.transcript_cache.key != Some(key)
            || self.transcript_cache.dirty
            || self.transcript_cache.transcript_len != conversation.transcript.len()
        {
            let rendered = render_transcript(
                conversation,
                area.width,
                self.full_activity_details,
                self.expanded_activity_groups,
                image_previews,
                if self.transcript_cache.key == Some(key) {
                    &self.transcript_cache.entries
                } else {
                    &[]
                },
            );
            self.transcript_cache.lines = Rc::from(rendered.lines);
            self.transcript_cache.content_starts = Rc::from(rendered.content_starts);
            self.transcript_cache.source_text = Rc::from(rendered.source_text);
            self.transcript_cache.source_ranges = Rc::from(rendered.source_ranges);
            self.transcript_cache.entries = rendered.entries;
            self.transcript_cache.key = Some(key);
            self.transcript_cache.transcript_len = conversation.transcript.len();
            self.transcript_cache.dirty = false;
        }
        self.transcript_cache.extra_lines = extra_lines;

        if self.history_scroll > 0
            && let Some(previous_max_scroll) = previous_max_scroll
        {
            // Keep the same top line as the distance to the bottom changes.
            let top = previous_max_scroll.saturating_sub(self.history_scroll);
            let max_scroll = self
                .transcript_cache
                .lines
                .len()
                .saturating_add(extra_lines)
                .saturating_sub(usize::from(area.height));
            self.history_scroll = max_scroll.saturating_sub(top);
        }

        let scroll = self.selection.update_rendered(
            Rc::clone(&self.transcript_cache.lines),
            Rc::clone(&self.transcript_cache.content_starts),
            Rc::clone(&self.transcript_cache.source_text),
            Rc::clone(&self.transcript_cache.source_ranges),
            extra_lines,
            area,
            self.history_scroll,
        );
        self.transcript_viewport = Some((area, scroll));
        let mut visible_lines = self
            .transcript_cache
            .lines
            .iter()
            .skip(scroll)
            .take(usize::from(area.height))
            .cloned()
            .collect::<Vec<_>>();
        let cached_len = self.transcript_cache.lines.len();
        if let Some(status_line) = live_status_line
            && cached_len >= scroll
            && cached_len - scroll < usize::from(area.height)
        {
            visible_lines.push(status_line);
        }
        let image_rows = transcript_image_rows(&self.transcript_cache.entries, image_previews);

        if let Some((hover_x, hover_y)) = self.hover_position
            && area.contains((hover_x, hover_y).into())
        {
            let line_index = scroll + usize::from(hover_y.saturating_sub(area.y));
            if let Some(line) = visible_lines.get_mut(line_index.saturating_sub(scroll))
                && self.link_at(hover_x, hover_y).is_some()
            {
                let column = usize::from(hover_x.saturating_sub(area.x));
                bold_hovered_text(line, column);
            }
            frame.render_widget(Paragraph::new(Text::from(visible_lines)), area);
        } else {
            frame.render_widget(Paragraph::new(Text::from(visible_lines)), area);
        }
        self.selection.highlight(frame);
        let image_previews = self
            .sent_image_previews
            .get(&session_id)
            .unwrap_or(&empty_previews);
        for (row, entry_id) in image_rows {
            if row < scroll || row >= scroll + usize::from(area.height) {
                continue;
            }
            let Some(previews) = image_previews.get(&entry_id) else {
                continue;
            };
            let y = area.y + (row - scroll) as u16;
            let image_height = previews
                .iter()
                .map(|preview| preview.size().height.saturating_add(2))
                .max()
                .unwrap_or_default()
                .min(area.bottom().saturating_sub(y));
            let marker_style = Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD);
            for marker_offset in 0..image_height {
                frame.render_widget(
                    Paragraph::new(Span::styled("▎", marker_style)),
                    Rect::new(area.x, y + marker_offset, 1, 1),
                );
            }
            draw_image_previews(
                frame,
                previews,
                area.x.saturating_add(2),
                y,
                area.right(),
                area.bottom().saturating_sub(y),
                |_, _| {},
            );
        }

        if let Some((hover_x, hover_y)) = self.hover_position
            && area.height >= 2
            && let Some(url) = self.link_at(hover_x, hover_y)
        {
            let preview_y = area.bottom().saturating_sub(1);
            let label = truncate_with_ellipsis(&url, area.width.saturating_sub(1));
            frame.render_widget(
                Paragraph::new(Span::styled(label, Style::default().fg(Color::DarkGray))),
                Rect::new(area.x, preview_y, area.width, 1),
            );
        }
    }

    pub(super) fn link_at(&self, column: u16, row: u16) -> Option<String> {
        let (area, scroll) = self.transcript_viewport?;
        if !area.contains((column, row).into()) {
            return None;
        }
        let line_index = scroll + usize::from(row.saturating_sub(area.y));
        let mut entry_start = 0;
        for rendered in &self.transcript_cache.entries {
            let entry_end = entry_start + rendered.lines.len();
            if (entry_start..entry_end).contains(&line_index) {
                let text = match &rendered.entry.content {
                    TranscriptContent::Assistant { text } => text.as_str(),
                    TranscriptContent::User { text, .. } => text.as_str(),
                    TranscriptContent::System { text } => text.as_str(),
                    TranscriptContent::Error { text } => text.as_str(),
                    TranscriptContent::Activity(_) => {
                        entry_start = entry_end;
                        continue;
                    }
                };
                return super::markdown::link_at(
                    text,
                    &rendered.lines[line_index - entry_start],
                    column.saturating_sub(area.x),
                    &self.working_dir,
                );
            }
            entry_start = entry_end;
        }
        None
    }

    pub(super) fn set_hover_position(&mut self, position: Option<(u16, u16)>) {
        self.hover_position = position;
    }
}

/// The token usage and cost of the open thread.
///
/// It is drawn centred over the whole frame and owns every key while it is open.
pub(crate) struct ContextPopupOverlay;

/// What a key asks of the context popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextIntent {
    Close,
}

/// The context popup's keys. It reads no state, so its bindings share the unit context.
const CONTEXT_BINDINGS: &[Binding<ContextIntent, ()>] = &[
    Binding::new(Key::AnyModifiers(KeyCode::Esc), ContextIntent::Close),
    Binding::new(Key::plain(KeyCode::Char('q')), ContextIntent::Close),
];

impl Overlay for ContextPopupOverlay {
    fn handle(&mut self, event: &Event, ctx: &mut OverlayContext<'_>) -> Outcome {
        let Event::Key(key) = event else {
            // Mouse clicks and scrolling still act on the transcript below it.
            return Outcome::Ignored;
        };
        if keys::resolve(CONTEXT_BINDINGS, *key, &()).is_some() {
            ctx.conversation.context_open = false;
        }
        Outcome::Consumed
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect, ctx: &mut OverlayContext<'_>) {
        let usage = ctx
            .app
            .conversation()
            .focused_session()
            .and_then(|session| session.context_usage.as_ref());
        draw_context_popup(frame, area, usage);
    }
}

fn draw_context_popup(frame: &mut ratatui::Frame<'_>, area: Rect, usage: Option<&ContextUsage>) {
    let accent = Color::Rgb(137, 180, 250);
    let muted = Style::default().fg(Color::Rgb(147, 153, 178));
    let content_height = match usage {
        Some(usage) => 2 + u16::from(usage.cost.is_some()),
        None => 1,
    };
    let popup = centered_rect(42, content_height + 2, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Rgb(88, 91, 112))),
        popup,
    );

    let content = popup.inner(Margin {
        horizontal: 1,
        vertical: 1,
    });
    let Some(usage) = usage else {
        frame.render_widget(
            Paragraph::new("No context usage reported yet").style(muted),
            content,
        );
        return;
    };

    let percent = if usage.size == 0 {
        0.0
    } else {
        (usage.used as f64 / usage.size as f64).clamp(0.0, 1.0)
    };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(u16::from(usage.cost.is_some())),
        ])
        .split(content);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(format_token_count(usage.used), Style::default().fg(accent)),
            Span::styled(
                format!(" / {} tokens", format_token_count(usage.size)),
                muted,
            ),
        ]))
        .alignment(ratatui::layout::Alignment::Center),
        rows[0],
    );
    frame.render_widget(
        Gauge::default()
            .ratio(percent)
            .gauge_style(Style::default().fg(accent).bg(Color::Rgb(49, 50, 68))),
        rows[1],
    );
    if let Some(cost) = &usage.cost {
        let cost_row = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(12)])
            .split(rows[2]);
        frame.render_widget(Paragraph::new("Session cost").style(muted), cost_row[0]);
        frame.render_widget(
            Paragraph::new(format_cost(cost))
                .alignment(ratatui::layout::Alignment::Right)
                .style(Style::default().fg(Color::Rgb(205, 214, 244))),
            cost_row[1],
        );
    }
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

fn format_token_count(tokens: u64) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=999_999 => format!("{:.1}k", tokens as f64 / 1_000.0),
        _ => format!("{:.1}M", tokens as f64 / 1_000_000.0),
    }
}

fn format_cost(cost: &t2code_harness::ContextCost) -> String {
    let Some(currency) = iso::find(&cost.currency) else {
        return format!("{:.2} {}", cost.amount, cost.currency);
    };
    let format = LocalFormat::from_locale(currency.locale);
    let amount = cost
        .amount
        .to_string()
        .replace('.', &format.exponent_separator.to_string());

    Money::from_str(&amount, currency)
        .map(|money| money.to_string())
        .unwrap_or_else(|_| format!("{:.2} {}", cost.amount, cost.currency))
}

fn draw_image_previews<'a>(
    frame: &mut ratatui::Frame<'_>,
    previews: impl IntoIterator<Item = &'a Protocol>,
    start_x: u16,
    y: u16,
    right: u16,
    max_height: u16,
    mut on_rect: impl FnMut(usize, Rect),
) {
    let mut x = start_x;
    for (index, preview) in previews.into_iter().enumerate() {
        let size = preview.size();
        let width = size.width.saturating_add(2).min(right.saturating_sub(x));
        let height = size.height.saturating_add(2).min(max_height);
        if width < 3 || height < 3 {
            break;
        }
        let rect = Rect::new(x, y, width, height);
        frame.render_widget(
            ratatui::widgets::Block::default().borders(ratatui::widgets::Borders::ALL),
            rect,
        );
        frame.render_widget(
            Image::new(preview),
            Rect::new(x + 1, y + 1, width - 2, height - 2),
        );
        on_rect(index, rect);
        x = x.saturating_add(width.saturating_add(1));
    }
}

fn bold_hovered_text(line: &mut Line<'static>, column: usize) {
    let mut span_start = 0;
    let Some((span_index, span)) = line.spans.iter().enumerate().find(|(_, span)| {
        let width = UnicodeWidthStr::width(span.content.as_ref());
        let contains_column = column >= span_start && column < span_start + width;
        if !contains_column {
            span_start += width;
        }
        contains_column
    }) else {
        return;
    };
    if span.style.add_modifier.contains(Modifier::UNDERLINED) {
        line.spans[span_index].style = span.style.add_modifier(Modifier::BOLD);
        return;
    }

    let local_column = column - span_start;
    let mut display_column = 0;
    let mut hovered_index = None;
    for (index, character) in span.content.char_indices() {
        let width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if local_column >= display_column && local_column < display_column + width {
            hovered_index = Some(index);
            break;
        }
        display_column += width;
    }
    let Some(index) = hovered_index else {
        return;
    };
    let start = span.content[..index]
        .rfind(char::is_whitespace)
        .map_or(0, |space| {
            space + span.content[space..].chars().next().unwrap().len_utf8()
        });
    let end = span.content[index..]
        .find(char::is_whitespace)
        .map_or(span.content.len(), |space| index + space);
    let style = span.style;
    let mut pieces = Vec::new();
    if start > 0 {
        pieces.push(Span::styled(span.content[..start].to_owned(), style));
    }
    pieces.push(Span::styled(
        span.content[start..end].to_owned(),
        style.add_modifier(Modifier::BOLD),
    ));
    if end < span.content.len() {
        pieces.push(Span::styled(span.content[end..].to_owned(), style));
    }
    line.spans.splice(span_index..=span_index, pieces);
}

fn render_transcript(
    conversation: &ThreadSession,
    width: u16,
    full_activity_details: bool,
    expanded_activity_groups: bool,
    image_previews: &HashMap<TranscriptMessageId, Vec<Protocol>>,
    cached: &[RenderedEntry],
) -> RenderedTranscript {
    let mut lines = Vec::new();
    let mut content_starts = Vec::new();
    let mut source_ranges = Vec::new();
    let mut source_text = String::new();
    let mut rendered_entries = Vec::with_capacity(conversation.transcript.len());
    let mut index = 0;
    while index < conversation.transcript.len() {
        let entry = &conversation.transcript[index];
        if matches!(&entry.content, TranscriptContent::Activity(_)) {
            let end = conversation.transcript[index..]
                .iter()
                .position(|item| !matches!(&item.content, TranscriptContent::Activity(_)))
                .map_or(conversation.transcript.len(), |offset| index + offset);
            let count = end - index;
            let noun = if count == 1 { "action" } else { "actions" };
            let group_start = lines.len();
            let chevron = if expanded_activity_groups {
                "▾ "
            } else {
                "▸ "
            };
            let shortcut = if expanded_activity_groups {
                " (Ctrl+Shift+T to collapse)"
            } else {
                " (Ctrl+Shift+T to expand)"
            };
            lines.push(Line::from(vec![
                Span::styled(chevron, Style::default().fg(Color::Gray)),
                Span::styled(format!("{count} {noun}"), Style::default().fg(Color::Gray)),
                Span::styled(shortcut, Style::default().fg(Color::DarkGray)),
            ]));
            content_starts.push(2);
            source_ranges.push(None);
            if expanded_activity_groups {
                rendered_entries.push(RenderedEntry {
                    entry: entry.clone(),
                    lines: lines[group_start..].to_vec(),
                    content_starts: content_starts[group_start..].to_vec(),
                    source_ranges: vec![None],
                    source_text: String::new(),
                });
                for activity_entry in &conversation.transcript[index..end] {
                    let TranscriptContent::Activity(activity) = &activity_entry.content else {
                        unreachable!();
                    };
                    let activity_start = lines.len();
                    lines.extend(render_activity(activity, width, full_activity_details));
                    content_starts.resize(lines.len(), 2);
                    source_ranges.resize(lines.len(), None);
                    lines.push(Line::default());
                    content_starts.push(0);
                    source_ranges.push(None);
                    rendered_entries.push(RenderedEntry {
                        entry: activity_entry.clone(),
                        lines: lines[activity_start..].to_vec(),
                        content_starts: content_starts[activity_start..].to_vec(),
                        source_ranges: source_ranges[activity_start..].to_vec(),
                        source_text: String::new(),
                    });
                }
            } else {
                lines.push(Line::default());
                content_starts.push(0);
                source_ranges.push(None);
                rendered_entries.push(RenderedEntry {
                    entry: entry.clone(),
                    lines: lines[group_start..].to_vec(),
                    content_starts: content_starts[group_start..].to_vec(),
                    source_ranges: source_ranges[group_start..].to_vec(),
                    source_text: String::new(),
                });
            }
            index = end;
            continue;
        }
        if let Some(cached_entry) = cached.iter().find(|old| old.entry == *entry) {
            let source_base = if cached_entry.source_text.is_empty() {
                source_text.len()
            } else {
                if !source_text.is_empty() {
                    source_text.push_str("\n\n");
                }
                let base = source_text.len();
                source_text.push_str(&cached_entry.source_text);
                base
            };
            lines.extend(cached_entry.lines.iter().cloned());
            content_starts.extend(cached_entry.content_starts.iter().copied());
            source_ranges.extend(cached_entry.source_ranges.iter().map(|range| {
                range
                    .as_ref()
                    .map(|range| source_base + range.start..source_base + range.end)
            }));
            rendered_entries.push(cached_entry.clone());
            index += 1;
            continue;
        }
        let start = lines.len();
        if matches!(entry.content, TranscriptContent::User { .. })
            && let Some(previews) = image_previews.get(&entry.id)
        {
            let image_height = previews
                .iter()
                .map(|preview| preview.size().height.saturating_add(2))
                .max()
                .unwrap_or_default();
            for _ in 0..image_height {
                lines.push(Line::default());
                content_starts.push(0);
                source_ranges.push(None);
            }
        }
        let (text, (marker, marker_style), repeat_marker, text_style) = match &entry.content {
            TranscriptContent::User { text, .. } => (
                text.as_str(),
                (
                    "▎ ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                true,
                Style::default().add_modifier(Modifier::BOLD),
            ),
            TranscriptContent::Assistant { text } => {
                let (rendered, local_ranges, logical_text) =
                    super::markdown::render(text, width, Style::default().fg(Color::White));
                if !source_text.is_empty() {
                    source_text.push_str("\n\n");
                }
                let source_base = source_text.len();
                source_text.push_str(&logical_text);
                lines.extend(rendered);
                content_starts.resize(lines.len(), 2);
                source_ranges.extend(
                    local_ranges
                        .iter()
                        .map(|range| Some(source_base + range.start..source_base + range.end)),
                );
                lines.push(Line::default());
                content_starts.push(0);
                source_ranges.push(None);
                rendered_entries.push(RenderedEntry {
                    entry: entry.clone(),
                    lines: lines[start..].to_vec(),
                    content_starts: content_starts[start..].to_vec(),
                    source_ranges: source_ranges[start..]
                        .iter()
                        .map(|range| {
                            range
                                .as_ref()
                                .map(|range| range.start - source_base..range.end - source_base)
                        })
                        .collect(),
                    source_text: logical_text,
                });
                index += 1;
                continue;
            }
            TranscriptContent::System { text } => (
                text.as_str(),
                ("• ", Style::default().fg(Color::DarkGray)),
                false,
                Style::default().fg(Color::DarkGray),
            ),
            TranscriptContent::Error { text } => (
                text.as_str(),
                (
                    "• ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                false,
                Style::default().fg(Color::Red),
            ),
            TranscriptContent::Activity(_) => unreachable!(),
        };

        let text = strip_ansi_escapes::strip_str(text);
        let marker_width = UnicodeWidthStr::width(marker);
        let continuation_indent = if repeat_marker {
            marker.to_owned()
        } else {
            " ".repeat(marker_width)
        };
        let mut is_first_line = true;
        for text_line in text.lines() {
            let first_indent = if is_first_line || repeat_marker {
                marker
            } else {
                continuation_indent.as_str()
            };
            for wrapped_line in
                wrap_with_indent(text_line, width, first_indent, &continuation_indent)
            {
                let (use_marker, content) = if is_first_line || repeat_marker {
                    (
                        true,
                        wrapped_line.strip_prefix(marker).unwrap_or(&wrapped_line),
                    )
                } else {
                    (
                        false,
                        wrapped_line
                            .strip_prefix(continuation_indent.as_str())
                            .unwrap_or(&wrapped_line),
                    )
                };
                let prefix = if use_marker {
                    Span::styled(marker, marker_style)
                } else {
                    Span::raw(continuation_indent.clone())
                };
                lines.push(Line::from(vec![
                    prefix,
                    Span::styled(content.to_owned(), text_style),
                ]));
                content_starts.push(marker_width);
                source_ranges.push(None);
                is_first_line = false;
            }
        }
        lines.push(Line::default());
        content_starts.push(0);
        source_ranges.push(None);
        rendered_entries.push(RenderedEntry {
            entry: entry.clone(),
            lines: lines[start..].to_vec(),
            content_starts: content_starts[start..].to_vec(),
            source_ranges: source_ranges[start..].to_vec(),
            source_text: String::new(),
        });
        index += 1;
    }
    RenderedTranscript {
        lines,
        content_starts,
        source_text,
        source_ranges,
        entries: rendered_entries,
    }
}

fn live_status_line(status: &AgentStatus, spinner_frame: usize) -> Line<'static> {
    let text_style = Style::default().fg(Color::DarkGray);
    if status.show_spinner() {
        Line::from(vec![
            Span::styled(
                super::spinner_glyph(spinner_frame),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(format!(" {}", status.text()), text_style),
        ])
    } else {
        Line::from(Span::styled(status.text().to_owned(), text_style))
    }
}

fn transcript_image_rows(
    entries: &[RenderedEntry],
    image_previews: &HashMap<TranscriptMessageId, Vec<Protocol>>,
) -> Vec<(usize, TranscriptMessageId)> {
    let mut row = 0;
    let mut image_rows = Vec::new();
    for rendered in entries {
        if image_previews.contains_key(&rendered.entry.id) {
            image_rows.push((row, rendered.entry.id.clone()));
        }
        row += rendered.lines.len();
    }
    image_rows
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

fn pending_steer_lines(conversation: &ThreadSession, width: u16) -> Vec<Line<'static>> {
    if conversation.pending_steers.is_empty() || width == 0 {
        return Vec::new();
    }

    let pending = &conversation.pending_steers;
    let mut lines = Vec::new();
    let first_visible = pending.len().saturating_sub(2);
    if first_visible > 0 {
        let noun = if first_visible == 1 {
            "steer"
        } else {
            "steers"
        };
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("{first_visible} earlier {noun}"), width),
            Style::default().fg(Color::DarkGray),
        )));
    }
    for pending_steer in &pending[first_visible..] {
        let label = if pending_steer.error.is_some() {
            "(Send failed)"
        } else {
            "(Steering)"
        };
        let label_width = UnicodeWidthStr::width(label) as u16;
        let show_label = width >= label_width + 4;
        let text_width = if show_label {
            width - label_width - 1
        } else {
            width
        };
        let preview = pending_steer
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let marker = if text_width == 1 { "▎" } else { "▎ " };
        let marker_width = UnicodeWidthStr::width(marker) as u16;
        let text = truncate_with_ellipsis(&preview, text_width.saturating_sub(marker_width));
        let style = if pending_steer.error.is_some() {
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
        if let Some(error) = &pending_steer.error {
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
    in_worktree: bool,
    model_settings: &ModelSettings,
    model_display_name: Option<&str>,
) {
    let thread_name = thread.map_or(UNTITLED_THREAD_TITLE, HarnessThread::title);

    let left = harness_footer(thread, model_settings, model_display_name);
    let mut right = vec![display_path(working_dir)];
    if in_worktree {
        right.push("In worktree".to_owned());
    }
    right.push(thread_name.to_owned());
    crate::footer::draw_split(frame, area, 2, [left], right);
}

fn harness_footer(
    thread: Option<&HarnessThread>,
    model_settings: &ModelSettings,
    model_display_name: Option<&str>,
) -> String {
    let model = model_display_name
        .or(model_settings.model.as_deref())
        .or_else(|| thread.map(|thread| thread.model.as_str()))
        .unwrap_or("unknown");
    let reasoning_effort = model_settings
        .reasoning_effort
        .as_deref()
        .or_else(|| thread.map(|thread| thread.reasoning_effort.as_str()))
        .unwrap_or("default");
    format!("{model} {reasoning_effort}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Screen;
    use crate::test_support::{
        apply_run_event, conversation_ui, dispatch, key, mouse_scroll, primary_text,
    };
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
    use image::ImageEncoder;
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_app::{
        conversation::{PendingSteer, TranscriptEntry},
        test_support::focused_session_mut,
    };
    use t2code_harness::{
        ActivityStatus, AgentActivity, AgentActivityKind, ApprovalDecision, ApprovalRequest,
        FileChangeKind, HarnessError, PromptImage, RunEvent, RunOutcome, SessionCommand,
        SessionHandle, test_support::TestHarness,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn archiving_after_confirmation_uses_replacement_thread_id() {
        let mut ui = conversation_ui();
        let harness = TestHarness::default();
        ui.show_threads();
        dispatch(&mut ui, key(KeyCode::Char('a')), &harness).await;
        apply_run_event(&mut ui, RunEvent::ThreadIdChanged("replacement".into()));
        dispatch(&mut ui, key(KeyCode::Char('y')), &harness).await;
        assert_eq!(harness.archived_threads.lock().unwrap()[0].1, "replacement");
        assert!(ui.app.threads().items().is_empty());
    }

    #[test]
    fn saved_user_images_render_above_their_message_after_reopening() {
        use ratatui_image::picker::{Picker, ProtocolType};

        let mut ui = conversation_ui();
        let pixels = image::RgbaImage::from_pixel(10, 20, image::Rgba([255, 0, 0, 255]));
        let mut image_data = Vec::new();
        image::codecs::png::PngEncoder::new(&mut image_data)
            .write_image(
                pixels.as_raw(),
                pixels.width(),
                pixels.height(),
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "activity-before-image".into(),
                content: TranscriptContent::Activity(command_activity("cargo test")),
            });
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "user-image".into(),
                content: TranscriptContent::User {
                    text: "inspect this".to_owned(),
                    images: vec![PromptImage {
                        mime_type: "image/png".to_owned(),
                        data: image_data.into(),
                    }],
                },
            });
        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Iterm2);
        ui.image_picker = Some(picker);
        ui.open_conversation();

        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let image_y = (0..20)
            .find(|&y| buffer[(3, y)].symbol().contains("]1337;File=inline=1;"))
            .expect("restored image is rendered");
        let row_text = |y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        let message_y = (0..20)
            .find(|&y| row_text(y).contains("inspect this"))
            .expect("user message is rendered");
        assert!(image_y < message_y);
        let session_id = ui.app.conversation().focused_id().expect("thread is open");
        let image_entry_id = TranscriptMessageId::from("user-image");
        let image_height = ui.conversation.sent_image_previews[&session_id][&image_entry_id][0]
            .size()
            .height
            + 2;
        assert_eq!(message_y - image_y, image_height - 1);
        assert_eq!(buffer[(0, image_y)].symbol(), "▎");
    }

    #[tokio::test]
    async fn text_paste_preserves_multiline_text_without_reading_the_clipboard() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.clipboard_image_loader = |_| panic!("text paste must not read the image clipboard");
        ui.conversation.input.insert_str("draft ");

        dispatch(&mut ui, Event::Paste("first\nsecond".to_owned()), &harness).await;

        assert_eq!(ui.conversation.input.lines(), &["draft first", "second"]);
        assert!(ui.conversation.pending_images.is_empty());
        assert!(ui.toasts.is_empty());
    }

    #[tokio::test]
    async fn empty_paste_and_image_shortcut_report_missing_images_without_changing_the_draft() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("draft");

        for event in [
            Event::Paste(String::new()),
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
        ] {
            dispatch(&mut ui, event, &harness).await;

            assert_eq!(ui.conversation.input.lines(), &["draft"]);
            assert!(ui.conversation.pending_images.is_empty());
            assert_eq!(ui.toasts.items().len(), 1);
            assert_eq!(
                ui.toasts.items()[0].message,
                "Image paste failed: test clipboard has no image"
            );
            ui.toasts.clear();
        }
    }

    #[tokio::test]
    async fn paste_events_and_shortcuts_add_images_with_previews() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.image_picker = Some(ratatui_image::picker::Picker::halfblocks());
        ui.clipboard_image_loader = |picker| {
            let rgba = image::RgbaImage::from_pixel(10, 10, image::Rgba([255, 0, 0, 255]));
            Ok(input::prepare_image(rgba, picker.as_ref()).unwrap())
        };

        ui.conversation.input.insert_str("describe this");
        for (index, event) in [
            Event::Paste(String::new()),
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
        ]
        .into_iter()
        .enumerate()
        {
            dispatch(&mut ui, event, &harness).await;

            assert_eq!(ui.conversation.input.lines(), &["describe this"]);
            assert_eq!(ui.conversation.pending_images.len(), index + 1);
            let pending = ui.conversation.pending_images.last().unwrap();
            assert_eq!(pending.image.mime_type, "image/png");
            assert!(pending.preview.is_some());
            assert!(ui.toasts.is_empty());
        }
    }

    #[tokio::test]
    async fn approvals_block_clipboard_access_for_paste_events_and_shortcuts() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.clipboard_image_loader = |_| panic!("approval must block clipboard access");
        ui.conversation.input.insert_str("draft");
        ui.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
            id: "approval".to_owned(),
            description: "cargo test".to_owned(),
        })));

        for event in [
            Event::Paste("ignored".to_owned()),
            Event::Paste(String::new()),
            Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
        ] {
            dispatch(&mut ui, event, &harness).await;
        }

        assert_eq!(ui.conversation.input.lines(), &["draft"]);
        assert!(ui.conversation.pending_images.is_empty());
        assert!(ui.toasts.is_empty());
    }

    #[tokio::test]
    async fn backspace_on_an_empty_prompt_removes_the_last_pending_image() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.add_pasted_image(
            PromptImage {
                mime_type: "image/png".to_owned(),
                data: b"first".to_vec().into(),
            },
            None,
        );
        ui.conversation.add_pasted_image(
            PromptImage {
                mime_type: "image/png".to_owned(),
                data: b"last".to_vec().into(),
            },
            None,
        );

        dispatch(
            &mut ui,
            crate::test_support::key(KeyCode::Backspace),
            &harness,
        )
        .await;

        assert_eq!(ui.conversation.pending_images.len(), 1);
        assert_eq!(
            ui.conversation.pending_images[0].image.data.as_ref(),
            b"first"
        );
    }

    #[tokio::test]
    async fn clicking_a_pending_image_removes_that_image() {
        use crossterm::event::{MouseButton, MouseEvent};
        use ratatui::layout::Size;
        use ratatui_image::{Resize, picker::Picker};

        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        ui.conversation.add_pasted_image(
            PromptImage {
                mime_type: "image/png".to_owned(),
                data: b"without-preview".to_vec().into(),
            },
            None,
        );
        let picker = Picker::halfblocks();
        let preview = picker
            .new_protocol(
                image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                    10,
                    10,
                    image::Rgba([255, 0, 0, 255]),
                )),
                Size::new(18, 6),
                Resize::Fit(None),
            )
            .unwrap();
        ui.conversation.add_pasted_image(
            PromptImage {
                mime_type: "image/png".to_owned(),
                data: b"with-preview".to_vec().into(),
            },
            Some(preview),
        );

        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let preview_area = ui.conversation.pending_images[1].area.unwrap();
        dispatch(
            &mut ui,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: preview_area.x,
                row: preview_area.y,
                modifiers: KeyModifiers::empty(),
            }),
            &harness,
        )
        .await;

        assert_eq!(ui.conversation.pending_images.len(), 1);
        assert_eq!(
            ui.conversation.pending_images[0].image.data.as_ref(),
            b"without-preview"
        );
    }

    #[tokio::test]
    async fn command_selection_menu_completes_input() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        dispatch(&mut ui, Event::Paste("/mo".to_owned()), &harness).await;

        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("/model"));
        assert!(rendered.contains("Select model and reasoning effort"));
        assert!(rendered.contains("› /model"));
        assert!(!rendered.contains("Tab"));
        let cells = &terminal.backend().buffer().content;
        assert!(cells.iter().any(|cell| {
            cell.symbol() == "/"
                && cell.fg == Color::Cyan
                && cell.modifier.contains(Modifier::BOLD)
                && cell.bg != Color::Rgb(38, 42, 50)
        }));
        assert!(cells.iter().any(|cell| {
            cell.symbol() == "S" && cell.fg == Color::Gray && cell.modifier.contains(Modifier::BOLD)
        }));
        assert!(cells.iter().any(|cell| {
            cell.symbol() == "›"
                && cell.modifier.contains(Modifier::BOLD)
                && cell.bg != Color::Rgb(38, 42, 50)
        }));

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["/model"]);
    }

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
    fn thinking_renders_as_dim_text_without_a_heading_inside_the_group() {
        let mut ui = conversation_ui();
        let transcript = &mut focused_session_mut(&mut ui.app).unwrap().transcript;
        transcript.push(TranscriptEntry {
            id: "thought-1".into(),
            content: TranscriptContent::Activity(AgentActivity {
                status: Some(ActivityStatus::Completed),
                kind: AgentActivityKind::Thinking {
                    text: "Weigh the two approaches.".to_owned(),
                },
            }),
        });
        transcript.push(TranscriptEntry {
            id: "activity-1".into(),
            content: TranscriptContent::Activity(command_activity("cargo test")),
        });
        let session = ui.app.conversation().focused_session().unwrap();

        let collapsed = render_transcript(session, 80, false, false, &HashMap::new(), &[])
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<String>();
        assert!(collapsed.contains("▸ 2 actions (Ctrl+Shift+T to expand)"));

        let expanded = render_transcript(session, 80, false, true, &HashMap::new(), &[]);
        let text = expanded
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<String>();
        assert!(text.contains("Weigh the two approaches."));
        assert!(!text.contains("Thought"));
        let thought = expanded
            .lines
            .iter()
            .find(|line| line.to_string().contains("Weigh the two approaches."))
            .expect("thinking text is rendered");
        assert_eq!(thought.to_string(), "  Weigh the two approaches.");
        assert!(
            thought
                .spans
                .iter()
                .all(|span| span.style.fg == Some(Color::DarkGray))
        );
    }

    #[test]
    fn activity_groups_collapse_without_losing_expanded_details() {
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .unwrap()
            .transcript
            .push(TranscriptEntry {
                id: "activity-1".into(),
                content: TranscriptContent::Activity(command_activity("cargo test")),
            });
        let session = ui.app.conversation().focused_session().unwrap();
        let collapsed = render_transcript(session, 80, false, false, &HashMap::new(), &[])
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<String>();
        assert!(collapsed.contains("▸ 1 action (Ctrl+Shift+T to expand)"));
        assert!(!collapsed.contains("cargo test"));

        let expanded = render_transcript(session, 80, false, true, &HashMap::new(), &[])
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<String>();
        assert!(expanded.contains("▾ 1 action (Ctrl+Shift+T to collapse)"));
        assert!(expanded.contains("Ran cargo test"));
    }

    #[test]
    fn activity_selection_skips_the_display_indent() {
        use crate::selection::Selection;

        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .unwrap()
            .transcript
            .push(TranscriptEntry {
                id: "activity-1".into(),
                content: TranscriptContent::Activity(command_activity("echo hello")),
            });
        let rendered = render_transcript(
            ui.app.conversation().focused_session().unwrap(),
            40,
            false,
            true,
            &HashMap::new(),
            &[],
        );
        assert_eq!(rendered.content_starts[0], 2);

        let mut selection = Selection::default();
        selection.update_rendered(
            Rc::from(rendered.lines),
            Rc::from(rendered.content_starts),
            Rc::from(rendered.source_text),
            Rc::from(rendered.source_ranges),
            0,
            ratatui::layout::Rect::new(0, 0, 40, 10),
            0,
        );
        selection.mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: KeyModifiers::empty(),
        });
        selection.mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 16,
            row: 1,
            modifiers: KeyModifiers::empty(),
        });

        assert_eq!(selection.text().as_deref(), Some("Ran echo hello"));
    }

    #[test]
    fn commands_and_markdown_code_use_the_default_theme() {
        let command = "printf 'hello'";
        let activity = render_activity(&command_activity(command), 80, false);
        let (markdown, _, _) =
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
    fn footer_uses_a_grey_dot_between_white_values() {
        use ratatui::{Terminal, backend::TestBackend};

        let working_dir = Path::new("workspace").join("t2code");
        let thread = HarnessThread {
            id: "thread-1".to_owned(),
            harness_id: t2code_harness::HarnessId::from("codex"),
            updated_at: None,
            name: Some("New thread".to_owned()),
            preview: String::new(),
            working_dir: None,
            model: "gpt-6.1-sol".to_owned(),
            reasoning_effort: "xhigh".to_owned(),
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| {
                draw_footer(
                    frame,
                    frame.area(),
                    &working_dir,
                    Some(&thread),
                    false,
                    &ModelSettings::default(),
                    None,
                )
            })
            .unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.starts_with("  gpt-6.1-sol xhigh"));
        assert!(text.ends_with("  "));
        let right_group = "workspace/t2code · New thread";
        let right_group_width = UnicodeWidthStr::width(right_group) as u16;
        let right_group_x = 100 - 2 - right_group_width;
        assert_eq!(
            text.chars()
                .skip(usize::from(right_group_x))
                .take(right_group.chars().count())
                .collect::<String>(),
            right_group,
            "footer text: {text:?}"
        );

        let separator_x = right_group_x + "workspace/t2code".len() as u16;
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
            .draw(|frame| {
                draw_footer(
                    frame,
                    frame.area(),
                    &working_dir,
                    None,
                    false,
                    &ModelSettings::default(),
                    None,
                )
            })
            .unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("~/projects/t2code · Untitled"));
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
    async fn up_and_down_scroll_the_transcript_when_there_are_no_prompts_to_recall() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "system-1".into(),
                content: TranscriptContent::System {
                    text: "thread opened".to_owned(),
                },
            });

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 1);
        assert_eq!(ui.conversation.input.lines(), &[""]);

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.history_scroll, 0);

        ui.conversation.input.insert_str("unfinished draft");
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["unfinished draft"]);
        assert_eq!(ui.conversation.history_scroll, 0);
    }

    #[tokio::test]
    async fn up_and_down_recall_prompts_after_reopening_and_restore_the_draft() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();

        ui.conversation.input.insert_str("first prompt");
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        apply_run_event(&mut ui, RunEvent::Finished(RunOutcome::Succeeded));

        ui.conversation.input.insert_str("second prompt");
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        ui.open_conversation();
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["second prompt"]);
        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &[""]);

        ui.conversation.input.insert_str("unfinished draft");
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["second prompt"]);

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["first prompt"]);

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["second prompt"]);

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["unfinished draft"]);
        assert_eq!(ui.conversation.history_scroll, 0);
        assert_eq!(
            &*harness.started_prompts.lock().unwrap(),
            &["first prompt", "second prompt"]
        );
    }

    #[tokio::test]
    async fn up_moves_to_the_top_of_a_multiline_draft_before_recalling_history() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "user-1".into(),
                content: TranscriptContent::User {
                    text: "previous prompt".to_owned(),
                    images: Vec::new(),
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

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["previous prompt"]);

        dispatch(&mut ui, key(KeyCode::Down), &harness).await;
        assert_eq!(
            ui.conversation.input.lines(),
            &["draft line one", "draft line two"]
        );
        assert_eq!(ui.conversation.history_scroll, 0);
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
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }

        for (id, answer, decision) in [
            ("allow", 'y', ApprovalDecision::Allow),
            ("deny", 'n', ApprovalDecision::Deny),
        ] {
            ui.conversation.history_scroll = 5;
            ui.apply_run_update(Some(RunEvent::ApprovalRequired(ApprovalRequest {
                id: id.to_owned(),
                description: "cargo test".to_owned(),
            })));
            assert_eq!(ui.conversation.history_scroll, 5);
            dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
            dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
            dispatch(&mut ui, Event::Paste("ignored".to_owned()), &harness).await;
            dispatch(&mut ui, key(KeyCode::PageUp), &harness).await;
            assert_eq!(ui.conversation.history_scroll, 5);
            dispatch(&mut ui, key(KeyCode::PageDown), &harness).await;
            assert_eq!(ui.conversation.history_scroll, 0);
            assert_eq!(ui.conversation.input.lines(), &[""]);
            let session = ui
                .app
                .conversation()
                .focused_session()
                .expect("thread is open");
            assert_eq!(session.approvals.len(), 1);
            assert!(session.transcript.is_empty());

            dispatch(&mut ui, key(KeyCode::Char(answer)), &harness).await;
            let Ok(SessionCommand::Approval(response)) = commands.try_recv() else {
                panic!("expected Approval command");
            };
            assert_eq!(response.id, id);
            assert!(matches!(
                (response.decision, decision),
                (ApprovalDecision::Allow, ApprovalDecision::Allow)
                    | (ApprovalDecision::Deny, ApprovalDecision::Deny)
            ));
            let session = ui
                .app
                .conversation()
                .focused_session()
                .expect("thread is open");
            assert!(session.approvals.is_empty());
            assert!(session.transcript.is_empty());
            assert_eq!(ui.screen, Screen::Conversation);
        }

        dispatch(&mut ui, Event::Paste("next prompt".to_owned()), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["next prompt"]);
        assert!(harness.started_threads.lock().unwrap().is_empty());
    }

    #[test]
    fn run_progress_and_errors_render_in_transcript_with_red_errors() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        ui.conversation.expanded_activity_groups = true;
        apply_run_event(
            &mut ui,
            RunEvent::Status(t2code_harness::AgentStatus::Working),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let row_text = |terminal: &Terminal<TestBackend>, y: u16| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(row_text(&terminal, 0).starts_with("⠋ Working"));
        assert_eq!(terminal.backend().buffer()[(0, 0)].fg, Color::Cyan);
        assert!(
            !ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .transcript
                .iter()
                .any(|entry| primary_text(entry) == "Working")
        );

        apply_run_event(&mut ui, RunEvent::Diagnostic("Codex failed".to_owned()));
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        assert_eq!(row_text(&terminal, 0).trim_end(), "• Codex failed");
        assert_eq!(terminal.backend().buffer()[(0, 0)].fg, Color::Red);
        assert_eq!(terminal.backend().buffer()[(2, 0)].fg, Color::Red);
        assert!(row_text(&terminal, 2).starts_with("⠋ Working"));

        apply_run_event(
            &mut ui,
            RunEvent::Finished(RunOutcome::Failed(HarnessError::ThreadBusy)),
        );
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        assert_eq!(
            row_text(&terminal, 2).trim_end(),
            "• This conversation already has a run in progress."
        );
        assert_eq!(terminal.backend().buffer()[(0, 2)].fg, Color::Red);
        assert_eq!(terminal.backend().buffer()[(2, 2)].fg, Color::Red);
        assert!(!(0..10).any(|y| row_text(&terminal, y).contains("Working")));
    }

    #[test]
    fn system_messages_render_with_dark_gray_dot_and_indented_continuations() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "system-1".into(),
                content: TranscriptContent::System {
                    text: "Cancelled\nsecond line".to_owned(),
                },
            });
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let row_text = |y: u16| {
            (0..40)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        };
        assert_eq!(row_text(0).trim_end(), "• Cancelled");
        assert_eq!(terminal.backend().buffer()[(0, 0)].fg, Color::DarkGray);
        assert_eq!(terminal.backend().buffer()[(2, 0)].fg, Color::DarkGray);
        assert_eq!(row_text(1).trim_end(), "  second line");
        assert_eq!(terminal.backend().buffer()[(2, 1)].fg, Color::DarkGray);
    }

    #[test]
    fn waiting_run_status_does_not_render_or_reserve_a_row() {
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "message-1".into(),
                content: TranscriptContent::System {
                    text: "first\nsecond\nthird\nfourth\nfifth\nsixth".to_owned(),
                },
            });
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let without_status = terminal.backend().buffer().clone();
        apply_run_event(
            &mut ui,
            RunEvent::Status(t2code_harness::AgentStatus::WaitingForApproval),
        );
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        assert_eq!(terminal.backend().buffer(), &without_status);
    }

    #[test]
    fn wrapped_transcript_continuations_indent_under_the_marker() {
        let mut ui = conversation_ui();
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "message-1".into(),
                content: TranscriptContent::Assistant {
                    text: "I traced Ghostty. named".to_owned(),
                },
            });
        let mut terminal = Terminal::new(TestBackend::new(13, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        ui.conversation.expanded_activity_groups = true;
        focused_session_mut(&mut ui.app).expect("thread is open").transcript.push(TranscriptEntry {
            id: "tool-1".into(),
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
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let row_text = |row| {
            (0..30)
                .map(|x| terminal.backend().buffer()[(x, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };

        assert!(row_text(0).starts_with("▾ 1 action"));
        assert!(row_text(1).starts_with("  Ran command"));
        assert!(row_text(1).ends_with("..."));
        assert!(row_text(2).contains("first output line"));
        assert!(row_text(3).contains("second output line"));
        assert_eq!(row_text(4), "  third output line");
        assert_eq!(row_text(5), "  + 1 line (ctrl+t to expand)");
        assert_eq!(terminal.backend().buffer()[(2, 2)].fg, Color::DarkGray);
    }

    #[test]
    fn full_command_activity_shows_all_text_in_the_default_foreground() {
        use ratatui::style::Color;

        let mut ui = conversation_ui();
        ui.conversation.full_activity_details = true;
        ui.conversation.expanded_activity_groups = true;
        ui.conversation.expanded_activity_groups = true;
        focused_session_mut(&mut ui.app).expect("thread is open").transcript.push(TranscriptEntry {
            id: "tool-1".into(),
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
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        ui.conversation.expanded_activity_groups = true;
        let mut paths = ["src/main.rs", "src/lib.rs"];
        for status in [ActivityStatus::Running, ActivityStatus::Completed] {
            for path in paths {
                apply_run_event(
                    &mut ui,
                    RunEvent::Activity {
                        item_id: format!("patch-1:file:{path}").into(),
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
            .conversation()
            .focused_session()
            .expect("thread is open");
        assert_eq!(session.transcript.len(), 2);
        assert_eq!(primary_text(&session.transcript[0]), "src/main.rs");
        assert_eq!(primary_text(&session.transcript[1]), "src/lib.rs");
        let mut terminal = Terminal::new(TestBackend::new(50, 20)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        assert!(text(&terminal).contains("Edited src/main.rs"));
        assert!(text(&terminal).contains("Edited src/lib.rs"));
        assert_eq!(text(&terminal).matches("@@ -1 +1 @@").count(), 2);
        assert_eq!(text(&terminal).matches("+new").count(), 2);
    }

    #[test]
    fn mcp_calls_are_rendered_as_mcp_activities() {
        let mut ui = conversation_ui();
        ui.conversation.expanded_activity_groups = true;
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript
            .push(TranscriptEntry {
                id: "mcp-call-1".into(),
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
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        let thread = focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .current_thread
            .as_mut()
            .unwrap();
        thread.working_dir = Some(thread_working_dir.clone());
        thread.model = "gpt-6.1-sol".to_owned();
        thread.reasoning_effort = "xhigh".to_owned();
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(&thread_working_dir.display().to_string()));
        assert!(text.contains(" · Test thread"));
        assert!(text.contains("gpt-6.1-sol xhigh"));

        let thread = focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .current_thread
            .as_mut()
            .unwrap();
        thread.name = None;
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(" · Untitled"));
        assert!(!text.contains("First prompt"));
    }

    #[test]
    fn renders_small_terminals_and_approval_details_without_a_real_terminal() {
        let mut ui = conversation_ui();
        apply_run_event(
            &mut ui,
            RunEvent::ApprovalRequired(ApprovalRequest {
                id: "approval-1".to_owned(),
                description: "$ cargo test".to_owned(),
            }),
        );
        for (width, height) in [(1, 1), (20, 8), (100, 28)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
            if width == 100 {
                let text = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert_eq!(text.matches("cargo test").count(), 1);
                assert!(!text.contains("Approval requested:"));
                assert!(text.contains("Allow this action?"));
                assert!(text.contains("allow y · deny n"));
                assert!(!text.contains("Waiting for approval"));
                assert!(!text.contains('┌'));
                assert!(!text.contains("Allow once?"));
                assert!(!text.contains("Run output"));
                assert!(!text.contains("t2code"));
                assert!(!text.contains("Enter send"));
                assert!(!text.contains("Prompt"));
                assert_ne!(terminal.backend().buffer()[(0, 0)].symbol(), "┌");

                let buffer = terminal.backend().buffer();
                let actions_y = (0..height)
                    .find(|y| {
                        (0..width)
                            .map(|x| buffer[(x, *y)].symbol())
                            .collect::<String>()
                            .contains("allow y · deny n")
                    })
                    .expect("approval choices are visible");
                for (x, color, bold) in [
                    (2, Color::Gray, false),
                    (8, Color::Gray, true),
                    (10, Color::DarkGray, false),
                    (12, Color::Gray, false),
                    (17, Color::Gray, true),
                ] {
                    let style = buffer[(x, actions_y)].style();
                    assert_eq!(style.fg, Some(color));
                    assert_eq!(style.add_modifier.contains(Modifier::BOLD), bold);
                    assert!(!style.add_modifier.contains(Modifier::UNDERLINED));
                }
            }
        }
    }

    #[test]
    fn elicitation_marker_stays_blue_through_the_footer() {
        use t2code_harness::{ElicitationForm, ElicitationMode, ElicitationRequest};

        let mut ui = conversation_ui();
        apply_run_event(
            &mut ui,
            RunEvent::ElicitationRequired(ElicitationRequest {
                id: "elicitation-1".to_owned(),
                blocks_turn: true,
                message: "Continue?".to_owned(),
                mode: ElicitationMode::Form(ElicitationForm {
                    custom_answers: Default::default(),
                    title: None,
                    description: None,
                    fields: Vec::new(),
                }),
            }),
        );
        let height = 12;
        let mut terminal = Terminal::new(TestBackend::new(40, height)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();

        let prompt_y = (0..height)
            .find(|&y| {
                (0..40)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("Continue?")
            })
            .expect("elicitation prompt is visible");
        for y in prompt_y..height {
            assert_eq!(buffer[(0, y)].symbol(), "▎");
            assert_eq!(buffer[(0, y)].fg, Color::Blue);
        }
    }

    #[test]
    fn approval_details_wrap_and_grow_while_choices_remain_visible() {
        let mut ui = conversation_ui();
        apply_run_event(
            &mut ui,
            RunEvent::ApprovalRequired(ApprovalRequest {
                id: "approval-1".to_owned(),
                description: "$ cargo test --workspace\n\nDownload dependencies with network access before running the full test suite.\nRequested write access: /tmp/t2code-tests"
                    .to_owned(),
            }),
        );
        for height in [8, 28] {
            let mut terminal = Terminal::new(TestBackend::new(40, height)).unwrap();
            terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
            let buffer = terminal.backend().buffer();
            let actions_y = height - 3;
            assert_eq!(buffer[(0, actions_y)].symbol(), "▎");
            assert_eq!(buffer[(0, actions_y)].fg, Color::Yellow);
            assert_eq!(buffer[(0, height - 1)].symbol(), "▎");
            assert_eq!(buffer[(0, height - 1)].fg, Color::Yellow);
            let rows = (0..height)
                .map(|y| {
                    let row = (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>();
                    let row = row.trim_end();
                    if let Some(row) = row.strip_prefix("▎") {
                        row.strip_prefix(' ').unwrap_or(row).to_owned()
                    } else {
                        row.to_owned()
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(rows[usize::from(height - 3)], "allow y · deny n");
            if height == 28 {
                let title_y = rows
                    .iter()
                    .position(|row| row == "Allow this action?")
                    .unwrap();
                let actions_y = rows
                    .iter()
                    .position(|row| row == "allow y · deny n")
                    .unwrap();
                assert_ne!(buffer[(0, title_y as u16 - 1)].symbol(), "▎");
                assert_eq!(buffer[(0, title_y as u16 + 1)].symbol(), "▎");
                assert_eq!(buffer[(0, actions_y as u16 - 1)].symbol(), "▎");
                assert_eq!(buffer[(0, actions_y as u16 + 1)].symbol(), "▎");
                assert_eq!(rows[title_y + 1], "");
                assert_eq!(rows[title_y + 2], "$ cargo test --workspace");
                assert_eq!(rows[title_y + 3], "");
                assert_eq!(rows[title_y + 4], "Download dependencies with network");
                assert_eq!(rows[title_y + 5], "access before running the full test");
                assert_eq!(rows[title_y + 6], "suite.");
                assert_eq!(rows[title_y + 7], "Requested write access: /tmp/t2code-");
                assert_eq!(rows[title_y + 8], "tests");
            } else {
                assert!(rows.iter().any(|row| row.ends_with("...")));
            }
        }
    }

    #[tokio::test]
    async fn prompt_is_not_underlined_and_enter_keys_have_the_requested_actions() {
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("plain prompt");
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
                    .conversation()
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
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let rows = (0..10)
            .map(|y| {
                (0..20)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();

        assert!(rows.iter().any(|row| row == "▎ 123456789012345678"));
        assert!(rows.iter().any(|row| row == "▎ 9012345"));
        assert_eq!(ui.conversation.input.lines(), &[prompt]);
    }

    #[test]
    fn word_wrapped_prompt_rows_remain_visible() {
        let mut ui = conversation_ui();
        ui.conversation
            .input
            .insert_str("1234567890 1234567890 1234567890");
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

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
    fn resizing_composer_reveals_the_first_prompt_line() {
        let mut ui = conversation_ui();
        ui.conversation
            .input
            .insert_str("first line\nsecond line\nthird line\nfourth line");
        let mut small_terminal = Terminal::new(TestBackend::new(30, 6)).unwrap();
        small_terminal
            .draw(|frame| crate::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.conversation.input.scroll_offset().0 > 0);

        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let buffer = terminal.backend().buffer();
        let rows = (0..10)
            .map(|y| (0..30).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("first line")));
        assert!(rows.iter().any(|row| row.contains("fourth line")));
    }

    #[test]
    fn idle_composer_has_no_placeholder_or_footer() {
        let mut ui = conversation_ui();
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
            row_text(17).starts_with("▎"),
            "row 17: {:?}, row 18: {:?}, row 19: {:?}",
            row_text(17),
            row_text(18),
            row_text(19)
        );
        assert!(row_text(18).starts_with("▎"), "row 18: {:?}", row_text(18));
        assert!(row_text(19).starts_with("▎"), "row 19: {:?}", row_text(19));
    }

    #[test]
    fn active_run_composer_has_no_footer_hints() {
        let mut ui = conversation_ui();
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();

        let (events, receiver) = mpsc::channel(1);
        let (cmd_tx, _commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                receiver,
                cmd_tx,
                CancellationToken::new(),
            ));
        }
        drop(events);

        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .transcript = vec![
            TranscriptEntry {
                id: "user".into(),
                content: TranscriptContent::User {
                    text: "inspect the project carefully\n\nkeep errors".to_owned(),
                    images: Vec::new(),
                },
            },
            TranscriptEntry {
                id: "assistant".into(),
                content: TranscriptContent::Assistant {
                    text: "I will inspect it.".to_owned(),
                },
            },
        ];
        let mut terminal = Terminal::new(TestBackend::new(22, 12)).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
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
        assert!(
            ui.app
                .submit_prompt("first".to_owned(), Vec::new(), &harness)
                .await
                .unwrap()
                .entry_id()
                .is_some()
        );
        ui.conversation.input.insert_str("next prompt");
        ui.conversation.history_scroll = 5;

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.conversation.input.lines(), &["next prompt"]);
        assert_eq!(ui.conversation.history_scroll, 5);
        assert_eq!(&*harness.started_prompts.lock().unwrap(), &["first"]);
    }

    #[tokio::test]
    async fn enter_steers_the_active_run_composer() {
        let harness = TestHarness::default();
        let mut ui = conversation_ui();
        let (_events, event_rx) = mpsc::channel(1);
        let (cmd_tx, mut commands) = mpsc::unbounded_channel();
        {
            let session = focused_session_mut(&mut ui.app).expect("thread is open");
            session.session = t2code_app::conversation::SessionState::InTurn(SessionHandle::new(
                event_rx,
                cmd_tx,
                CancellationToken::new(),
            ));
        }
        let backend = tokio::spawn(async move {
            let Some(SessionCommand::Steer(request)) = commands.recv().await else {
                panic!("expected Steer command");
            };
            assert_eq!(request.text, "please check this");
            request.id
        });
        ui.conversation.input.insert_str("please check this");

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        let id = backend.await.unwrap();
        assert_eq!(ui.conversation.input.lines(), &[""]);
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );
        assert_eq!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .pending_steers
                .len(),
            1
        );
        let lines = pending_steer_lines(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open"),
            60,
        );
        assert_eq!(lines.len(), 1);
        let row = lines[0].to_string();
        assert!(row.starts_with("▎ please check this"));
        assert!(row.ends_with("(Steering)"));
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 60);
        apply_run_event(
            &mut ui,
            RunEvent::SteerAccepted {
                id,
                text: "please check this".to_owned(),
            },
        );
        assert_eq!(
            primary_text(
                &ui.app
                    .conversation()
                    .focused_session()
                    .expect("thread is open")
                    .transcript[0]
            ),
            "please check this"
        );
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .pending_steers
                .is_empty()
        );
        assert!(harness.started_prompts.lock().unwrap().is_empty());
    }

    #[test]
    fn rejected_steer_stays_visible_above_the_composer() {
        let mut ui = conversation_ui();
        ui.conversation.input.insert_str("another draft");
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .pending_steers
            .push(PendingSteer {
                id: "steer-1".to_owned(),
                text: "please check this".to_owned(),
                images: Vec::new(),
                error: Some("turn already completed".to_owned()),
            });

        apply_run_event(
            &mut ui,
            RunEvent::SteerRejected {
                id: "steer-1".to_owned(),
                error: HarnessError::Other("turn already completed".to_owned()),
            },
        );

        assert_eq!(ui.conversation.input.lines(), &["another draft"]);
        let lines = pending_steer_lines(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open"),
            60,
        );
        assert_eq!(lines.len(), 2);
        let row = lines[0].to_string();
        assert!(row.starts_with("▎ please check this"));
        assert!(row.ends_with("(Send failed)"));
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 60);
        assert_eq!(lines[1].to_string(), "  turn already completed");
    }

    #[test]
    fn rejected_steer_returns_to_an_empty_composer() {
        let mut ui = conversation_ui();
        let image = PromptImage {
            mime_type: "image/png".to_owned(),
            data: vec![1, 2, 3].into(),
        };
        focused_session_mut(&mut ui.app)
            .expect("thread is open")
            .pending_steers
            .push(PendingSteer {
                id: "steer-1".to_owned(),
                text: "please check this".to_owned(),
                images: vec![image.clone()],
                error: None,
            });

        apply_run_event(
            &mut ui,
            RunEvent::SteerRejected {
                id: "steer-1".to_owned(),
                error: HarnessError::Other("turn already completed".to_owned()),
            },
        );

        assert_eq!(ui.conversation.input.lines(), &["please check this"]);
        assert_eq!(ui.conversation.pending_images.len(), 1);
        assert_eq!(ui.conversation.pending_images[0].image, image);
        assert!(
            ui.app
                .conversation()
                .focused_session()
                .expect("thread is open")
                .pending_steers
                .is_empty()
        );
        assert_eq!(ui.toasts.items().len(), 1);
        assert_eq!(
            ui.toasts.items()[0].message,
            "Could not steer: turn already completed"
        );
    }

    #[test]
    fn the_context_popup_closes_on_esc_and_q() {
        use crossterm::event::KeyEvent;

        let resolve = |key: KeyEvent| keys::resolve(CONTEXT_BINDINGS, key, &());
        for (key, expected) in [
            (
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                Some(ContextIntent::Close),
            ),
            (
                KeyEvent::new(KeyCode::Esc, KeyModifiers::CONTROL),
                Some(ContextIntent::Close),
            ),
            (
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                Some(ContextIntent::Close),
            ),
            (
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
                None,
            ),
            (KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), None),
        ] {
            assert_eq!(resolve(key), expected, "{key:?}");
        }
    }
}
