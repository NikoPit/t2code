use crate::{App, conversation::ThreadSession, threads::Threads};

pub fn threads_mut(app: &mut App) -> &mut Threads {
    &mut app.threads
}

pub fn focused_session_mut(app: &mut App) -> Option<&mut ThreadSession> {
    app.conversation.focused_session_mut()
}
