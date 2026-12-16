//! Mapping OpenCode sessions and messages into t2code threads and loaded transcripts.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

use t2code_harness::{HarnessId, HarnessThread, LoadedThread};

use crate::{
    HARNESS_ID,
    protocol::{MessageWithParts, Session},
    translate,
};

/// Maps a listed session into the thread record the TUI shows.
///
/// A session listing carries no first-message preview, and fetching one per thread would cost a
/// request each, so `preview` stays empty and the app fills it from local activity.
pub(crate) fn thread(session: &Session, display_names: &BTreeMap<String, String>) -> HarnessThread {
    let model = session.model_ref().map(|model| {
        display_names
            .get(&model.to_id())
            .cloned()
            .unwrap_or_else(|| model.to_id())
    });
    HarnessThread {
        id: session.id.clone(),
        harness_id: HarnessId::from(HARNESS_ID),
        updated_at: session
            .time
            .updated
            .map(|updated| UNIX_EPOCH + Duration::from_millis(updated)),
        name: session.title(),
        preview: String::new(),
        working_dir: session.directory.as_deref().map(PathBuf::from),
        model,
        reasoning_effort: session.variant(),
    }
}

/// Whether a listed session should appear in the thread list.
///
/// Archived sessions are hidden, and so are the child sessions OpenCode creates for subagent work:
/// they are not threads the user opened.
pub(crate) fn is_listable(session: &Session) -> bool {
    !session.is_archived() && session.parent_id.is_none()
}

/// Builds the loaded transcript of a thread.
pub(crate) fn loaded_thread(
    session: Option<&Session>,
    messages: Vec<MessageWithParts>,
) -> LoadedThread {
    let mut loaded = LoadedThread {
        title: session.and_then(Session::title),
        ..LoadedThread::default()
    };
    for message in &messages {
        loaded.messages.extend(translate::replay_message(message));
    }
    loaded
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use t2code_harness::{ThreadMessageContent, TranscriptMessageId};

    use super::*;

    #[test]
    fn maps_sessions_into_threads_with_model_display_names() {
        let session: Session = serde_json::from_value(json!({
            "id": "ses_1",
            "title": "Fix the parser",
            "directory": "/repo",
            "model": {"id": "claude-sonnet-4", "providerID": "anthropic", "variant": "high"},
            "time": {"created": 1_700_000_000_000_u64, "updated": 1_700_000_100_000_u64}
        }))
        .unwrap();
        let names = BTreeMap::from([(
            "anthropic/claude-sonnet-4".to_owned(),
            "Claude Sonnet 4".to_owned(),
        )]);
        let thread = thread(&session, &names);
        assert_eq!(thread.id, "ses_1");
        assert_eq!(thread.harness_id.as_str(), "opencode");
        assert_eq!(thread.name.as_deref(), Some("Fix the parser"));
        assert_eq!(thread.title(), "Fix the parser");
        assert_eq!(thread.preview, "");
        assert_eq!(thread.working_dir, Some(PathBuf::from("/repo")));
        assert_eq!(thread.model.as_deref(), Some("Claude Sonnet 4"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            thread.updated_at,
            Some(UNIX_EPOCH + Duration::from_millis(1_700_000_100_000))
        );
    }

    #[test]
    fn keeps_the_raw_model_id_when_the_catalog_does_not_know_it() {
        let session: Session = serde_json::from_value(json!({
            "id": "ses_1",
            "model": {"id": "mystery", "providerID": "custom"},
            "time": {"created": 1, "updated": 2}
        }))
        .unwrap();
        assert!(thread(&session, &BTreeMap::new()).model.is_some());
        assert_eq!(
            thread(&session, &BTreeMap::new()).model.as_deref(),
            Some("custom/mystery")
        );
        assert_eq!(thread(&session, &BTreeMap::new()).name, None);
    }

    #[test]
    fn hides_archived_and_subagent_sessions() {
        let archived: Session = serde_json::from_value(json!({
            "id": "ses_1", "time": {"created": 1, "updated": 2, "archived": 3.5}
        }))
        .unwrap();
        assert!(!is_listable(&archived));

        let child: Session = serde_json::from_value(json!({
            "id": "ses_2", "parentID": "ses_1", "time": {"created": 1, "updated": 2}
        }))
        .unwrap();
        assert!(!is_listable(&child));

        let root: Session =
            serde_json::from_value(json!({"id": "ses_3", "time": {"created": 1, "updated": 2}}))
                .unwrap();
        assert!(is_listable(&root));
    }

    #[test]
    fn loads_history_in_message_order_with_the_session_title() {
        let session: Session = serde_json::from_value(json!({
            "id": "ses_1", "title": "History", "time": {"created": 1, "updated": 2}
        }))
        .unwrap();
        let messages = serde_json::from_value(json!([
            {"info": {"id": "msg_1", "role": "user"}, "parts": [{"id": "prt_1", "type": "text", "text": "hi"}]},
            {"info": {"id": "msg_2", "role": "assistant"}, "parts": [{"id": "prt_2", "type": "text", "text": "hello"}]}
        ]))
        .unwrap();

        let loaded = loaded_thread(Some(&session), messages);
        assert_eq!(loaded.title.as_deref(), Some("History"));
        assert_eq!(loaded.context_usage, None);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(
            loaded.messages[0].id,
            TranscriptMessageId::from("msg_1".to_owned())
        );
        assert!(matches!(
            &loaded.messages[0].content,
            ThreadMessageContent::User { text, .. } if text == "hi"
        ));
        assert!(matches!(
            &loaded.messages[1].content,
            ThreadMessageContent::Assistant { text } if text == "hello"
        ));
    }
}
