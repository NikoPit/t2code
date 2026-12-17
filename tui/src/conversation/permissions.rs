use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState},
};
use t2code_app::App;
use t2code_harness::PermissionMode;
use unicode_width::UnicodeWidthStr;

use crate::wrapping::truncate_with_ellipsis;

struct PermissionModeOption {
    mode: PermissionMode,
    label: &'static str,
    description: &'static str,
}

const OPTIONS: [PermissionModeOption; 3] = [
    PermissionModeOption {
        mode: PermissionMode::ReadOnly,
        label: "Read-only",
        description: "Restrict to read-only operations; writes require approval",
    },
    PermissionModeOption {
        mode: PermissionMode::Auto,
        label: "Auto",
        description: "Allow edits and commands in workspace; ask for risky actions",
    },
    PermissionModeOption {
        mode: PermissionMode::FullAccess,
        label: "Full access",
        description: "Unrestricted access without sandbox or approval prompts",
    },
];

#[derive(Default)]
pub(crate) struct PermissionPicker {
    selected: Option<usize>,
}

impl PermissionPicker {
    pub(crate) fn is_open(&self) -> bool {
        self.selected.is_some()
    }

    pub(crate) fn open(&mut self, current: PermissionMode) {
        self.selected = OPTIONS
            .iter()
            .position(|option| option.mode == current)
            .or(Some(0));
    }

    pub(crate) fn close(&mut self) {
        self.selected = None;
    }

    pub(crate) fn accepts_repeat(&self, key: KeyEvent) -> bool {
        key.modifiers.is_empty()
            && matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k')
            )
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent, app: &mut App) {
        let Some(selected) = self.selected else {
            return;
        };
        if key.code == KeyCode::Esc {
            self.close();
            return;
        }
        if !key.modifiers.is_empty() {
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = Some((selected + OPTIONS.len() - 1) % OPTIONS.len());
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = Some((selected + 1) % OPTIONS.len());
            }
            KeyCode::Enter => {
                app.set_focused_permission_mode(OPTIONS[selected].mode);
                self.close();
            }
            _ => {}
        }
    }

    pub(crate) fn draw(&self, frame: &mut ratatui::Frame<'_>, active: PermissionMode) {
        let Some(selected) = self.selected else {
            return;
        };
        let area = frame.area();
        let width = area.width.min(76);
        let height = area.height.min((OPTIONS.len() + 2) as u16);
        let dialog = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, dialog);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let label_width = OPTIONS
            .iter()
            .map(|option| option.label.width())
            .max()
            .unwrap_or(0);
        let row_width = usize::from(inner.width).saturating_sub(2);
        let items = OPTIONS
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let is_selected = index == selected;
                let is_active = option.mode == active;
                let label_style = match (is_selected, is_active) {
                    (true, true) => Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                    (true, false) => Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                    (false, true) => Style::default().fg(Color::Cyan),
                    (false, false) => Style::default().fg(Color::White),
                };
                let description_style = if is_selected {
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let padding = " ".repeat(label_width - option.label.width() + 2);
                let available_desc =
                    row_width.saturating_sub(option.label.width() + padding.width());
                let desc = truncate_with_ellipsis(option.description, available_desc as u16);
                ListItem::new(Line::from(vec![
                    Span::styled(option.label, label_style),
                    Span::raw(padding),
                    Span::styled(desc, description_style),
                ]))
            })
            .collect::<Vec<_>>();
        let list = List::new(items).highlight_symbol(Line::from(Span::styled(
            "› ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        frame.render_stateful_widget(
            list,
            inner,
            &mut ListState::default().with_selected(Some(selected)),
        );
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use ratatui::{Terminal, backend::TestBackend};
    use t2code_harness::{
        PermissionMode,
        test_support::{TestHarness, test_thread},
    };

    use crate::{
        Screen, Tui,
        mode::Mode,
        test_support::{dispatch, key, test_harnesses, test_refresh_results},
    };

    fn render_text(ui: &mut Tui, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| crate::draw(frame, ui)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn open_conversation_ui(config: t2code_app::Config) -> (Tui, TestHarness) {
        let harness = TestHarness::default();
        let mut ui = Tui::new(std::env::temp_dir(), test_harnesses(), config);
        ui.app
            .apply_thread_refresh_results(test_refresh_results(Ok(vec![test_thread()])));
        ui.app
            .open_loaded_thread(test_thread(), t2code_harness::LoadedThread::default());
        ui.screen = Screen::Conversation;
        (ui, harness)
    }

    #[tokio::test]
    async fn permissions_command_opens_picker_and_updates_focused_session() {
        let (mut ui, harness) = open_conversation_ui(t2code_app::Config::default());
        ui.conversation.input.insert_str("/permissions");

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.mode(), Mode::PermissionPicker);
        assert!(ui.conversation.input.lines().iter().all(|l| l.is_empty()));

        let rendered = render_text(&mut ui, 80, 20);
        assert!(rendered.contains("Read-only"));
        assert!(rendered.contains("Auto"));
        assert!(rendered.contains("Full access"));

        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| crate::draw(frame, &mut ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..20)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>();
        let selected_row = rows
            .iter()
            .position(|row| row.contains("›") && row.contains("Auto"))
            .unwrap() as u16;
        let desc_col = rows[usize::from(selected_row)].find("Allow edits").unwrap() as u16;
        assert_eq!(
            buffer[(desc_col, selected_row)].fg,
            ratatui::style::Color::DarkGray
        );

        // Starts on Auto (index 1). Up moves to Read-only (0), j moves to Auto (1),
        // j moves to Full access (2), k moves back to Auto (1), Up moves to Read-only (0).
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('j')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('j')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Char('k')), &harness).await;
        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;

        assert_eq!(ui.mode(), Mode::Conversation);
        assert_eq!(ui.app.focused_permission_mode(), PermissionMode::ReadOnly);
        assert_eq!(ui.app.config().permission_mode, PermissionMode::Auto);
    }

    #[tokio::test]
    async fn permissions_picker_escape_cancels_without_changing_mode() {
        let (mut ui, harness) = open_conversation_ui(t2code_app::Config {
            permission_mode: PermissionMode::FullAccess,
            ..t2code_app::Config::default()
        });
        ui.conversation.input.insert_str("/permissions");

        dispatch(&mut ui, key(KeyCode::Enter), &harness).await;
        assert_eq!(ui.mode(), Mode::PermissionPicker);

        dispatch(&mut ui, key(KeyCode::Up), &harness).await;
        dispatch(&mut ui, key(KeyCode::Esc), &harness).await;

        assert_eq!(ui.mode(), Mode::Conversation);
        assert_eq!(ui.app.focused_permission_mode(), PermissionMode::FullAccess);
    }
}
