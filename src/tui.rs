mod conversation;
mod footer;
mod threads;

use crate::app::{App, Screen};

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    match app.screen {
        Screen::Threads => threads::draw(frame, app),
        Screen::Conversation => conversation::draw(frame, app),
    }
}
