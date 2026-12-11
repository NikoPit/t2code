use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use t2code_app::{App, quota::HarnessQuotaState};
use t2code_harness::{
    HarnessId, QuotaMeter, QuotaMeterStatus, QuotaPool, QuotaPoolState, QuotaSnapshot,
};

use crate::HarnessDescriptor;

#[derive(Default)]
pub(crate) struct QuotaView {
    open: bool,
    target_harness: Option<HarnessId>,
    scroll: usize,
    pub(crate) refresh_requested: bool,
}

impl QuotaView {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn request_refresh(&mut self) {
        self.refresh_requested = true;
    }

    pub(crate) fn open(&mut self, target_harness: Option<HarnessId>, app: &App) {
        self.open = true;
        self.target_harness = target_harness;
        self.scroll = 0;
        let needs_fetch = match &self.target_harness {
            Some(id) => app
                .quotas()
                .get(id)
                .is_none_or(|entry| entry.state.is_none() && !entry.loading),
            None => !app.quotas().any_loading(),
        };
        if needs_fetch {
            self.request_refresh();
        }
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) => {
                if (key.code == KeyCode::Esc && key.modifiers.is_empty())
                    || (key.code == KeyCode::Char('q') && key.modifiers.is_empty())
                    || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
                {
                    self.close();
                    return;
                }
                if key.modifiers.is_empty() {
                    match key.code {
                        KeyCode::Char('r') => self.request_refresh(),
                        KeyCode::Up | KeyCode::Char('k') => {
                            self.scroll = self.scroll.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            self.scroll = self.scroll.saturating_add(1);
                        }
                        KeyCode::PageUp => {
                            self.scroll = self.scroll.saturating_sub(5);
                        }
                        KeyCode::PageDown => {
                            self.scroll = self.scroll.saturating_add(5);
                        }
                        KeyCode::Home => {
                            self.scroll = 0;
                        }
                        _ => {}
                    }
                }
            }
            Event::Mouse(mouse) if mouse.modifiers.is_empty() => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.scroll = self.scroll.saturating_sub(3);
                }
                MouseEventKind::ScrollDown => {
                    self.scroll = self.scroll.saturating_add(3);
                }
                _ => {}
            },
            _ => {}
        }
    }

    pub(crate) fn draw(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        app: &App,
        harnesses: &[HarnessDescriptor],
        spinner_frame: usize,
    ) {
        if !self.open {
            return;
        }
        let visible_harnesses = self.visible_harnesses(harnesses);
        let title = if visible_harnesses.len() == 1 {
            format!(" Quota ({}) ", visible_harnesses[0].display_name)
        } else {
            " Quota ".to_owned()
        };

        let mut lines = Vec::<Line<'static>>::new();
        let multiple = visible_harnesses.len() > 1;
        for (index, harness) in visible_harnesses.iter().enumerate() {
            if index > 0 {
                lines.push(Line::default());
            }
            if multiple {
                lines.push(Line::from(Span::styled(
                    harness.display_name.clone(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            match app.quotas().get(&harness.id) {
                Some(entry) if entry.loading && entry.snapshot().is_none() => {
                    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                    let spinner = SPINNER[spinner_frame % SPINNER.len()];
                    lines.push(Line::from(vec![
                        Span::styled(spinner, Style::default().fg(Color::Cyan)),
                        Span::styled(" Loading quota...", Style::default().fg(Color::DarkGray)),
                    ]));
                }
                Some(entry) => match &entry.state {
                    Some(HarnessQuotaState::Available(snapshot)) => {
                        if snapshot.pools.is_empty() {
                            lines.push(Line::from(Span::styled(
                                "No quota data available yet.",
                                Style::default().fg(Color::DarkGray),
                            )));
                        } else {
                            render_snapshot(&mut lines, snapshot, SystemTime::now());
                        }
                    }
                    Some(HarnessQuotaState::Unsupported) => {
                        lines.push(Line::from(Span::styled(
                            "Quota reporting is not supported by this harness.",
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                    Some(HarnessQuotaState::Error(error)) => {
                        lines.push(Line::from(Span::styled(
                            format!("Could not load quota: {error}"),
                            Style::default().fg(Color::Red),
                        )));
                    }
                    None => {
                        lines.push(Line::from(Span::styled(
                            "No quota data available yet.",
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                },
                None => {
                    lines.push(Line::from(Span::styled(
                        "No quota data available yet.",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                "No harnesses available.",
                Style::default().fg(Color::DarkGray),
            )));
        }

        let area = frame.area();
        let width = area.width.min(76);
        let content_height = lines.len().max(1);
        let height = area
            .height
            .saturating_sub(2)
            .max(3)
            .min((content_height + 3).min(u16::MAX as usize) as u16);
        let dialog = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, dialog);
        let hint = if app.quotas().any_loading() {
            " refreshing...  [Esc] close "
        } else {
            " [r] refresh  [Esc] close "
        };
        let block = Block::default()
            .title(title)
            .title_bottom(Line::from(Span::styled(
                hint,
                Style::default().fg(Color::DarkGray),
            )))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let max_scroll = lines.len().saturating_sub(usize::from(inner.height));
        self.scroll = self.scroll.min(max_scroll);
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .wrap(Wrap { trim: false })
                .scroll((self.scroll.min(u16::MAX as usize) as u16, 0)),
            inner,
        );
    }

    fn visible_harnesses<'a>(
        &self,
        harnesses: &'a [HarnessDescriptor],
    ) -> Vec<&'a HarnessDescriptor> {
        if let Some(target) = &self.target_harness
            && let Some(found) = harnesses.iter().find(|descriptor| descriptor.id == *target)
        {
            return vec![found];
        }
        harnesses.iter().collect()
    }
}

/// Builds a compact footer badge for the most urgent meter in a harness snapshot.
///
/// Returns `None` when the harness has no cached quota snapshot or no displayable meter.
pub(crate) fn footer_badge(app: &App, harness_id: Option<&HarnessId>) -> Option<Line<'static>> {
    let snapshot = harness_id.and_then(|id| app.quotas().snapshot(id))?;
    let meter = most_urgent_meter(snapshot)?;
    let label = short_meter_label(meter);
    let status_color = meter_color(meter);
    let value = if let Some(percent) = meter.used_percent {
        format!("{label} {}%", percent.round() as i64)
    } else {
        let amount = format_meter_amount(meter)?;
        format!("{label} {amount}")
    };
    Some(Line::from(Span::styled(
        value,
        Style::default().fg(status_color),
    )))
}

fn most_urgent_meter(snapshot: &QuotaSnapshot) -> Option<&QuotaMeter> {
    snapshot
        .pools
        .iter()
        .flat_map(|pool| pool.meters.iter())
        .filter(|meter| {
            meter.used_percent.is_some()
                || meter.used.is_some()
                || meter.remaining.is_some()
                || matches!(
                    meter.status,
                    Some(QuotaMeterStatus::Warning | QuotaMeterStatus::Exceeded)
                )
        })
        .max_by(|a, b| meter_urgency(a).total_cmp(&meter_urgency(b)))
}

fn meter_urgency(meter: &QuotaMeter) -> f64 {
    let status_boost = match meter.status {
        Some(QuotaMeterStatus::Exceeded) => 10_000.0,
        Some(QuotaMeterStatus::Warning) => 1_000.0,
        _ => 0.0,
    };
    status_boost + meter.used_percent.unwrap_or(0.0)
}

fn meter_color(meter: &QuotaMeter) -> Color {
    match meter.status {
        Some(QuotaMeterStatus::Exceeded) => Color::Red,
        Some(QuotaMeterStatus::Warning) => Color::Yellow,
        _ => match meter.used_percent {
            Some(pct) if pct >= 100.0 => Color::Red,
            Some(pct) if pct >= 80.0 => Color::Yellow,
            _ => Color::Gray,
        },
    }
}

fn render_snapshot(lines: &mut Vec<Line<'static>>, snapshot: &QuotaSnapshot, now: SystemTime) {
    for (pool_index, pool) in snapshot.pools.iter().enumerate() {
        if pool_index > 0 {
            lines.push(Line::default());
        }
        lines.push(render_pool_heading(pool));
        for meter in &pool.meters {
            lines.push(render_meter_line(meter, now));
        }
    }
}

fn render_pool_heading(pool: &QuotaPool) -> Line<'static> {
    let title = pool
        .label
        .as_deref()
        .filter(|label| !label.trim().is_empty())
        .unwrap_or(&pool.pool_id);
    let mut spans = vec![Span::styled(
        title.to_owned(),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )];
    match pool.state {
        Some(QuotaPoolState::Exhausted) => {
            spans.push(Span::styled(
                " (exhausted)",
                Style::default().fg(Color::Red),
            ));
        }
        Some(QuotaPoolState::Unavailable) => {
            spans.push(Span::styled(
                " (unavailable)",
                Style::default().fg(Color::DarkGray),
            ));
        }
        Some(QuotaPoolState::Available) | None => {}
    }
    if let Some(description) = pool
        .description
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        spans.push(Span::styled(
            format!(" · {description}"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    Line::from(spans)
}

fn render_meter_line(meter: &QuotaMeter, now: SystemTime) -> Line<'static> {
    let label = meter_display_label(meter);
    let color = meter_color(meter);
    let mut spans = vec![Span::styled(
        format!("  {label:<18}"),
        Style::default().fg(Color::Gray),
    )];

    if let Some(percent) = meter.used_percent {
        let clamped = percent.clamp(0.0, 100.0);
        let filled = ((clamped / 100.0) * 12.0).round() as usize;
        let empty = 12usize.saturating_sub(filled);
        spans.push(Span::styled(
            format!("[{}{}] ", "█".repeat(filled), "░".repeat(empty)),
            Style::default().fg(color),
        ));
        spans.push(Span::styled(
            format!("{:>3}%", percent.round() as i64),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }

    if let Some(amount) = format_meter_amount(meter) {
        if meter.used_percent.is_some() {
            spans.push(Span::styled("  ", Style::default()));
        }
        spans.push(Span::styled(amount, Style::default().fg(Color::White)));
    }

    if let Some(resets) = meter
        .resets_at
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        spans.push(Span::styled(
            format!("  resets {}", format_reset_time(resets, now)),
            Style::default().fg(Color::DarkGray),
        ));
    }

    Line::from(spans)
}

fn meter_display_label(meter: &QuotaMeter) -> String {
    if let Some(label) = meter
        .label
        .as_deref()
        .filter(|label| !label.trim().is_empty())
    {
        return label.to_owned();
    }
    if let Some(window) = meter.window.as_deref().and_then(short_window_label) {
        return format!("{window} limit");
    }
    meter.meter_id.clone()
}

fn short_meter_label(meter: &QuotaMeter) -> String {
    if let Some(window) = meter.window.as_deref().and_then(short_window_label) {
        return window;
    }
    if let Some(label) = meter
        .label
        .as_deref()
        .filter(|label| !label.trim().is_empty())
    {
        return label.to_owned();
    }
    meter.meter_id.clone()
}

fn short_window_label(duration: &str) -> Option<String> {
    let rest = duration.strip_prefix('P')?;
    if let Some(time) = rest.strip_prefix('T') {
        if let Some(hours) = time.strip_suffix('H')
            && hours.chars().all(|c| c.is_ascii_digit())
            && !hours.is_empty()
        {
            return Some(format!("{hours}h"));
        }
        if let Some(mins) = time.strip_suffix('M')
            && mins.chars().all(|c| c.is_ascii_digit())
            && !mins.is_empty()
        {
            return Some(format!("{mins}m"));
        }
    } else if let Some(days) = rest.strip_suffix('D')
        && days.chars().all(|c| c.is_ascii_digit())
        && !days.is_empty()
    {
        return Some(format!("{days}d"));
    } else if let Some(months) = rest.strip_suffix('M')
        && months.chars().all(|c| c.is_ascii_digit())
        && !months.is_empty()
    {
        return Some(format!("{months}mo"));
    }
    None
}

fn format_meter_amount(meter: &QuotaMeter) -> Option<String> {
    let unit = meter.unit.as_deref().filter(|u| !u.trim().is_empty());
    match (meter.used, meter.limit, meter.remaining) {
        (Some(used), Some(limit), _) => Some(format!(
            "{} / {}",
            format_quantity(used, unit),
            format_quantity(limit, unit)
        )),
        (Some(used), None, _) => Some(format!("{} used", format_quantity(used, unit))),
        (None, _, Some(remaining)) => Some(format!("{} left", format_quantity(remaining, unit))),
        (None, Some(limit), None) => Some(format!("limit {}", format_quantity(limit, unit))),
        (None, None, None) => None,
    }
}

fn format_quantity(value: f64, unit: Option<&str>) -> String {
    match unit {
        Some("USD") => format!("${value:.2}"),
        Some("EUR") => format!("€{value:.2}"),
        Some("GBP") => format!("£{value:.2}"),
        Some(code) if code.len() == 3 && code.chars().all(|c| c.is_ascii_uppercase()) => {
            format!("{value:.2} {code}")
        }
        Some(other) => format!("{} {other}", format_number(value)),
        None => format_number(value),
    }
}

fn format_number(value: f64) -> String {
    if (value - value.round()).abs() < 1e-6 {
        format!("{}", value.round() as i64)
    } else {
        let formatted = format!("{value:.2}");
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

fn format_reset_time(rfc3339: &str, now: SystemTime) -> String {
    let Some(target_unix) = parse_rfc3339_utc_seconds(rfc3339) else {
        return rfc3339.to_owned();
    };
    let now_unix = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;
    let delta = target_unix - now_unix;
    if delta <= 0 {
        return "now".to_owned();
    }
    let total_mins = (delta + 59) / 60;
    let days = total_mins / (24 * 60);
    let hours = (total_mins % (24 * 60)) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        if hours > 0 {
            format!("in {days}d {hours}h")
        } else {
            format!("in {days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("in {hours}h {mins}m")
        } else {
            format!("in {hours}h")
        }
    } else {
        format!("in {mins}m")
    }
}

/// Minimal RFC 3339 UTC/offset timestamp parser returning Unix epoch seconds.
fn parse_rfc3339_utc_seconds(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let year: i64 = input.get(0..4)?.parse().ok()?;
    if bytes.get(4) != Some(&b'-') {
        return None;
    }
    let month: i64 = input.get(5..7)?.parse().ok()?;
    if bytes.get(7) != Some(&b'-') {
        return None;
    }
    let day: i64 = input.get(8..10)?.parse().ok()?;
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let hour: i64 = input.get(11..13)?.parse().ok()?;
    if bytes.get(13) != Some(&b':') {
        return None;
    }
    let minute: i64 = input.get(14..16)?.parse().ok()?;
    if bytes.get(16) != Some(&b':') {
        return None;
    }
    let second: i64 = input.get(17..19)?.parse().ok()?;
    let mut rest = &input[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        rest = &after_dot[digits..];
    }
    let tz_offset_secs = if rest.eq_ignore_ascii_case("z") {
        0_i64
    } else if rest.len() == 6
        && matches!(rest.as_bytes()[0], b'+' | b'-')
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.as_bytes()[0] == b'+' { 1 } else { -1 };
        let tz_h: i64 = rest.get(1..3)?.parse().ok()?;
        let tz_m: i64 = rest.get(4..6)?.parse().ok()?;
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        return None;
    };

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset_secs)
}

/// Howard Hinnant's civil-from-days inverse (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_app::Config;
    use t2code_app::quota::HarnessQuotaResult;

    fn sample_snapshot() -> QuotaSnapshot {
        QuotaSnapshot {
            pools: vec![
                QuotaPool {
                    pool_id: "plan".to_owned(),
                    label: Some("Plan usage".to_owned()),
                    description: None,
                    state: Some(QuotaPoolState::Available),
                    meters: vec![
                        QuotaMeter {
                            meter_id: "five_hour".to_owned(),
                            label: Some("5-hour limit".to_owned()),
                            used_percent: Some(42.0),
                            used: None,
                            limit: None,
                            remaining: None,
                            unit: None,
                            window: Some("PT5H".to_owned()),
                            resets_at: Some("2026-12-11T18:00:00Z".to_owned()),
                            status: Some(QuotaMeterStatus::Ok),
                        },
                        QuotaMeter {
                            meter_id: "seven_day".to_owned(),
                            label: Some("Weekly limit".to_owned()),
                            used_percent: Some(88.0),
                            used: None,
                            limit: None,
                            remaining: None,
                            unit: None,
                            window: Some("P7D".to_owned()),
                            resets_at: None,
                            status: Some(QuotaMeterStatus::Warning),
                        },
                    ],
                },
                QuotaPool {
                    pool_id: "extra".to_owned(),
                    label: Some("Extra usage".to_owned()),
                    description: None,
                    state: Some(QuotaPoolState::Available),
                    meters: vec![QuotaMeter {
                        meter_id: "monthly".to_owned(),
                        label: Some("Monthly cap".to_owned()),
                        used_percent: Some(24.8),
                        used: Some(12.4),
                        limit: Some(50.0),
                        remaining: None,
                        unit: Some("USD".to_owned()),
                        window: Some("P1M".to_owned()),
                        resets_at: None,
                        status: Some(QuotaMeterStatus::Ok),
                    }],
                },
            ],
        }
    }

    #[test]
    fn footer_badge_picks_most_urgent_meter() {
        let mut app = App::new(std::env::temp_dir(), Config::default());
        let id = HarnessId::from("test");
        app.apply_quota_results(vec![HarnessQuotaResult {
            harness_id: id.clone(),
            harness_name: "Test".to_owned(),
            result: Ok(Some(sample_snapshot())),
        }]);

        let badge = footer_badge(&app, Some(&id)).expect("badge should render");
        let text = badge
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(text, "7d 88%");
        assert_eq!(badge.spans[0].style.fg, Some(Color::Yellow));
    }

    #[test]
    fn formats_currency_and_other_units_without_fabricating_missing_values() {
        assert_eq!(format_quantity(12.4, Some("USD")), "$12.40");
        assert_eq!(format_quantity(300.0, Some("requests")), "300 requests");
        assert_eq!(format_quantity(118.5, Some("credits")), "118.5 credits");
        assert_eq!(format_quantity(50.0, None), "50");
    }

    #[test]
    fn formats_relative_reset_countdown() {
        let base = UNIX_EPOCH
            + Duration::from_secs(parse_rfc3339_utc_seconds("2026-12-11T15:45:00Z").unwrap() as u64);
        assert_eq!(format_reset_time("2026-12-11T18:00:00Z", base), "in 2h 15m");
        assert_eq!(format_reset_time("2026-12-13T18:00:00Z", base), "in 2d 2h");
        assert_eq!(format_reset_time("2026-12-11T15:00:00Z", base), "now");
    }

    #[test]
    fn renders_quota_modal_with_pools_and_amounts() {
        let mut app = App::new(std::env::temp_dir(), Config::default());
        let id = HarnessId::from("test");
        app.apply_quota_results(vec![HarnessQuotaResult {
            harness_id: id.clone(),
            harness_name: "Test".to_owned(),
            result: Ok(Some(sample_snapshot())),
        }]);
        let mut view = QuotaView::default();
        view.open(Some(id.clone()), &app);
        let harnesses = vec![HarnessDescriptor::new(id, "Test")];

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, &app, &harnesses, 0))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("Quota (Test)"));
        assert!(screen.contains("Plan usage"));
        assert!(screen.contains("5-hour limit"));
        assert!(screen.contains("42%"));
        assert!(screen.contains("Extra usage"));
        assert!(screen.contains("$12.40 / $50.00"));
    }
}
