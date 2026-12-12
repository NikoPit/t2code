use std::io::ErrorKind;

use agent_client_protocol::{
    ErrorCode, is_connection_terminated, is_incoming_transport_closed,
    v1::schema::QuotaExceededErrorData,
};
use serde_json::Value;
use t2code_harness::HarnessError;

/// Returns whether an ACP error indicates a missing or unpersisted session/resource.
pub(crate) fn is_not_found(error: &agent_client_protocol::Error) -> bool {
    if error.code == ErrorCode::RESOURCE_NOT_FOUND {
        return true;
    }
    let details = error_text(error).to_ascii_lowercase();
    details.contains("no rollout found")
        || details.contains("session not found")
        || details.contains("thread not found")
        || details.contains("unknown session")
}

/// Returns whether an ACP error is a transport/auth failure that should not be swallowed by fallbacks.
pub(crate) fn is_fatal_session_error(error: &agent_client_protocol::Error) -> bool {
    error.code == ErrorCode::AUTH_REQUIRED
        || is_connection_terminated(error)
        || is_incoming_transport_closed(error)
}

/// Classifies ACP and transport errors into backend-independent harness errors.
pub(crate) fn normalize(error: anyhow::Error) -> HarnessError {
    if let Some(harness_error) = error.downcast_ref::<HarnessError>() {
        return harness_error.clone();
    }
    if error.is::<tokio::time::error::Elapsed>() {
        return HarnessError::Timeout;
    }
    if let Some(acp_error) = error.downcast_ref::<agent_client_protocol::Error>() {
        if is_connection_terminated(acp_error) || is_incoming_transport_closed(acp_error) {
            return HarnessError::Disconnected;
        }
        if acp_error.code == ErrorCode::QUOTA_EXCEEDED {
            let parsed = acp_error
                .data
                .clone()
                .and_then(|data| serde_json::from_value::<QuotaExceededErrorData>(data).ok());
            let message = collapse_whitespace(&acp_error.message);
            return HarnessError::QuotaExceeded {
                message: if message.is_empty() {
                    "Quota exceeded".to_owned()
                } else {
                    message
                },
                pool_id: parsed
                    .as_ref()
                    .and_then(|data| data.pool_id.as_ref().map(ToString::to_string)),
                meter_id: parsed
                    .as_ref()
                    .and_then(|data| data.meter_id.as_ref().map(ToString::to_string)),
                resets_at: parsed.and_then(|data| data.resets_at),
            };
        }
        let details = error_text(acp_error).to_ascii_lowercase();
        if details.contains("already has an active turn") {
            return HarnessError::ThreadBusy;
        }
        if details.contains("already has an active writer") {
            return HarnessError::ThreadInUse;
        }
    }
    if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
        if io_error.kind() == ErrorKind::TimedOut {
            return HarnessError::Timeout;
        }
        if matches!(
            io_error.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
        ) {
            return HarnessError::Disconnected;
        }
    }
    HarnessError::Other(format_single_line(&error))
}

/// Formats an `anyhow::Error` chain onto a single readable line, avoiding pretty-printed JSON newlines.
fn format_single_line(error: &anyhow::Error) -> String {
    let parts = error
        .chain()
        .map(|cause| {
            if let Some(acp_error) = cause.downcast_ref::<agent_client_protocol::Error>() {
                format_acp_error(acp_error)
            } else {
                collapse_whitespace(&cause.to_string())
            }
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    parts.join(": ")
}

fn format_acp_error(error: &agent_client_protocol::Error) -> String {
    let base = if error.message.trim().is_empty() {
        error.code.to_string()
    } else {
        collapse_whitespace(&error.message)
    };
    let Some(data) = &error.data else {
        return base;
    };
    let detail = format_error_data(data);
    if detail.is_empty() {
        base
    } else if base.eq_ignore_ascii_case("internal error") {
        detail
    } else {
        format!("{base}: {detail}")
    }
}

fn format_error_data(data: &Value) -> String {
    match data {
        Value::Null => String::new(),
        Value::String(text) => collapse_whitespace(text),
        Value::Object(map) => {
            for key in ["details", "message", "error"] {
                if let Some(value) = map.get(key) {
                    let text = match value {
                        Value::String(text) => collapse_whitespace(text),
                        Value::Object(nested) => nested
                            .get("message")
                            .and_then(Value::as_str)
                            .map(collapse_whitespace)
                            .unwrap_or_else(|| value.to_string()),
                        _ => value.to_string(),
                    };
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
            collapse_whitespace(&data.to_string())
        }
        other => collapse_whitespace(&other.to_string()),
    }
}

fn error_text(error: &agent_client_protocol::Error) -> String {
    let mut parts = Vec::new();
    if !error.message.is_empty() {
        parts.push(error.message.clone());
    }
    if let Some(data) = &error.data {
        collect_strings(data, &mut parts);
    }
    parts.join(" ")
}

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                collect_strings(val, out);
            }
        }
        _ => {}
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_harness_errors_and_classifies_io_failures() {
        let busy = anyhow::Error::from(HarnessError::ThreadBusy).context("start failed");
        assert_eq!(normalize(busy), HarnessError::ThreadBusy);

        let broken_pipe =
            anyhow::Error::from(std::io::Error::from(ErrorKind::BrokenPipe)).context("write");
        assert_eq!(normalize(broken_pipe), HarnessError::Disconnected);

        let io_timeout =
            anyhow::Error::from(std::io::Error::from(ErrorKind::TimedOut)).context("read");
        assert_eq!(normalize(io_timeout), HarnessError::Timeout);

        let permission_denied =
            anyhow::Error::from(std::io::Error::from(ErrorKind::PermissionDenied));
        let expected = format!("{permission_denied:#}");
        assert_eq!(normalize(permission_denied), HarnessError::Other(expected));
    }

    #[tokio::test]
    async fn classifies_tokio_timeouts() {
        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(
            normalize(anyhow::Error::from(elapsed).context("ACP request timed out")),
            HarnessError::Timeout
        );
    }

    #[test]
    fn identifies_resource_not_found_and_missing_rollout_errors() {
        let not_found = agent_client_protocol::Error::new(ErrorCode::RESOURCE_NOT_FOUND, "missing");
        assert!(is_not_found(&not_found));

        let codex_rollout = agent_client_protocol::Error::internal_error()
            .data(json!({"details": "no rollout found for thread id 019c-test"}));
        assert!(is_not_found(&codex_rollout));

        assert!(!is_not_found(
            &agent_client_protocol::Error::invalid_params()
        ));
    }

    #[test]
    fn formats_acp_error_data_on_a_single_line() {
        let acp_error = agent_client_protocol::Error::internal_error()
            .data(json!({"details": "something failed\nwith details"}));
        let normalized =
            normalize(anyhow::Error::from(acp_error).context("could not resume Codex session"));
        assert_eq!(
            normalized,
            HarnessError::Other(
                "could not resume Codex session: something failed with details".to_owned()
            )
        );
    }

    #[test]
    fn classifies_active_turn_and_writer_conflicts() {
        let busy = agent_client_protocol::Error::internal_error()
            .data(json!({"details": "thread abc already has an active turn"}));
        assert_eq!(normalize(busy.into()), HarnessError::ThreadBusy);

        let in_use = agent_client_protocol::Error::internal_error()
            .data(json!({"details": "thread abc already has an active writer"}));
        assert_eq!(normalize(in_use.into()), HarnessError::ThreadInUse);
    }

    #[test]
    fn classifies_quota_exceeded_errors() {
        let with_data =
            agent_client_protocol::Error::new(ErrorCode::QUOTA_EXCEEDED, "5-hour limit reached")
                .data(json!({
                    "poolId": "plan",
                    "meterId": "five_hour",
                    "resetsAt": "2026-12-11T18:00:00Z"
                }));
        assert_eq!(
            normalize(with_data.into()),
            HarnessError::QuotaExceeded {
                message: "5-hour limit reached".to_owned(),
                pool_id: Some("plan".to_owned()),
                meter_id: Some("five_hour".to_owned()),
                resets_at: Some("2026-12-11T18:00:00Z".to_owned()),
            }
        );

        let without_data = agent_client_protocol::Error::new(ErrorCode::QUOTA_EXCEEDED, "");
        assert_eq!(
            normalize(without_data.into()),
            HarnessError::QuotaExceeded {
                message: "Quota exceeded".to_owned(),
                pool_id: None,
                meter_id: None,
                resets_at: None,
            }
        );
    }
}
