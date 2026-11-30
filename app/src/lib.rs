pub mod conversation;
pub mod threads;

use std::path::PathBuf;

use t2code_harness::Harness;

pub struct App {
    pub working_dir: PathBuf,
    pub threads: threads::Threads,
    pub conversation: conversation::Conversation,
}

impl App {
    pub fn new(working_dir: PathBuf) -> Self {
        Self {
            working_dir,
            threads: threads::Threads::new(),
            conversation: conversation::Conversation::new(),
        }
    }

    pub async fn initialize(&mut self, harness: &impl Harness) {
        self.refresh_threads(harness).await;
    }
}

#[cfg(test)]
mod tests {
    use super::App;
    use std::path::PathBuf;
    use t2code_harness::test_support::{TestHarness, test_thread};

    #[tokio::test]
    async fn thread_operations_load_history_without_terminal_state() {
        let harness = TestHarness::default();
        let mut app = App::new(std::env::temp_dir());
        app.initialize(&harness).await;
        assert_eq!(app.threads.items, vec![test_thread()]);

        app.create_thread(&harness).await.unwrap();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .current_thread,
            Some(test_thread())
        );
        assert!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript
                .is_empty()
        );

        let mut thread = test_thread();
        let working_dir = PathBuf::from("workspace/thread");
        thread.working_dir = Some(working_dir.clone());
        app.open_thread(thread, &harness).await.unwrap();
        assert_eq!(
            app.conversation
                .focused_session()
                .expect("thread is open")
                .transcript[0]
                .primary_text(),
            "Saved prompt"
        );
        assert_eq!(
            &*harness.loaded_threads.lock().unwrap(),
            &[(working_dir, "thread-1".to_owned())]
        );
        assert!(app.threads.status.is_none());
    }
}
