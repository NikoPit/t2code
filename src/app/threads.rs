use anyhow::Result;
use crossterm::event::{Event, KeyCode, MouseEventKind};
use std::path::PathBuf;

use super::{App, Screen, status::StatusMessage};
use crate::harness::{Harness, HarnessThread};

#[derive(Default)]
pub(crate) struct ThreadsScreen {
    pub(crate) items: Vec<HarnessThread>,
    pub(crate) selected: usize,
    pub(crate) status: Option<StatusMessage>,
}

impl ThreadsScreen {
    pub(super) fn new() -> Self {
        Self {
            status: Some(StatusMessage::info("Loading threads")),
            ..Self::default()
        }
    }

    pub(crate) fn selected_thread(&self) -> Option<&HarnessThread> {
        self.items.get(self.selected)
    }

    pub(crate) fn move_selection_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub(crate) fn move_selection_down(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1).min(self.items.len() - 1);
        }
    }

    fn scroll_selection(&mut self, kind: MouseEventKind) {
        let move_selection = match kind {
            MouseEventKind::ScrollUp => Self::move_selection_up,
            MouseEventKind::ScrollDown => Self::move_selection_down,
            _ => return,
        };
        for _ in 0..3 {
            move_selection(self);
        }
    }

    async fn refresh(
        &mut self,
        working_dir: &std::path::Path,
        selected_id: Option<String>,
        harness: &impl Harness,
    ) {
        self.status = Some(StatusMessage::info("Loading threads"));
        match harness.list_threads(working_dir).await {
            Ok(items) => {
                self.items = group_threads_by_directory(items);
                self.selected = selected_id
                    .and_then(|id| self.items.iter().position(|thread| thread.id == id))
                    .unwrap_or_else(|| self.selected.min(self.items.len().saturating_sub(1)));
                self.status = None;
            }
            Err(error) => {
                self.status = Some(StatusMessage::error(format!(
                    "Could not load threads: {error:#}"
                )))
            }
        }
    }
}

fn group_threads_by_directory(threads: Vec<HarnessThread>) -> Vec<HarnessThread> {
    let mut groups = Vec::<(Option<PathBuf>, Vec<HarnessThread>)>::new();
    for thread in threads {
        let directory = thread.working_dir.clone();
        if let Some((_, group)) = groups.iter_mut().find(|(path, _)| *path == directory) {
            group.push(thread);
        } else {
            groups.push((directory, vec![thread]));
        }
    }
    groups
        .into_iter()
        .flat_map(|(_, threads)| threads)
        .collect()
}

impl App {
    pub(super) async fn handle_threads_event(&mut self, event: Event, harness: &impl Harness) {
        let key = match event {
            Event::Key(key) => key,
            Event::Mouse(mouse) => {
                self.threads.scroll_selection(mouse.kind);
                return;
            }
            _ => return,
        };
        let result = match key.code {
            KeyCode::Up => {
                self.threads.move_selection_up();
                Ok(())
            }
            KeyCode::Down => {
                self.threads.move_selection_down();
                Ok(())
            }
            KeyCode::Enter => self.open_thread(harness).await,
            KeyCode::Char('n') => self.create_thread(harness).await,
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.threads.status = Some(StatusMessage::error(error.to_string()));
        }
    }

    pub(super) async fn refresh_threads(&mut self, harness: &impl Harness) {
        let selected_id = self
            .conversation
            .current_thread
            .as_ref()
            .map(|thread| thread.id.clone())
            .or_else(|| {
                self.threads
                    .selected_thread()
                    .map(|thread| thread.id.clone())
            });
        self.threads
            .refresh(&self.working_dir, selected_id, harness)
            .await;
    }

    pub(super) async fn create_thread(&mut self, harness: &impl Harness) -> Result<()> {
        self.threads.status = Some(StatusMessage::info("Creating thread"));
        let thread = harness.create_thread(&self.working_dir).await?;
        self.conversation.open(thread, Vec::new());
        self.screen = Screen::Conversation;
        self.threads.status = None;
        Ok(())
    }

    pub(super) async fn open_thread(&mut self, harness: &impl Harness) -> Result<()> {
        let Some(thread) = self.threads.selected_thread().cloned() else {
            return Ok(());
        };
        self.threads.status = Some(StatusMessage::info("Loading conversation"));
        let working_dir = thread.working_dir.as_deref().unwrap_or(&self.working_dir);
        let messages = harness.load_thread(working_dir, &thread.id).await?;
        self.conversation.open(thread, messages);
        self.screen = Screen::Conversation;
        self.threads.status = None;
        Ok(())
    }

    pub(super) async fn show_threads(&mut self, harness: &impl Harness) {
        self.screen = Screen::Threads;
        self.refresh_threads(harness).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, working_dir: &str) -> HarnessThread {
        HarnessThread {
            id: id.to_owned(),
            name: None,
            preview: String::new(),
            working_dir: Some(PathBuf::from(working_dir)),
        }
    }

    #[test]
    fn groups_threads_without_changing_the_order_within_each_directory() {
        let grouped = group_threads_by_directory(vec![
            thread("first-1", "first"),
            thread("second", "second"),
            thread("first-2", "first"),
        ]);

        let ids = grouped
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first-1", "first-2", "second"]);
    }
}
