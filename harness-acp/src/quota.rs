use std::time::Duration;

use agent_client_protocol::{
    Agent,
    v1::{
        ConnectionTo,
        schema::{
            InitializeResponse, QuotaMeter as AcpQuotaMeter,
            QuotaMeterStatus as AcpQuotaMeterStatus, QuotaPool as AcpQuotaPool,
            QuotaPoolState as AcpQuotaPoolState, QuotaStatusRequest, QuotaStatusResponse,
            QuotaStatusUpdateNotification,
        },
    },
};
use anyhow::{Context, Result};
use t2code_harness::{QuotaMeter, QuotaMeterStatus, QuotaPool, QuotaPoolState, QuotaSnapshot};

use crate::connection::send_request_raw;

pub(crate) fn snapshot_from_response(response: QuotaStatusResponse) -> QuotaSnapshot {
    snapshot_from_pools(response.pools)
}

pub(crate) fn snapshot_from_notification(
    notification: QuotaStatusUpdateNotification,
) -> QuotaSnapshot {
    snapshot_from_pools(notification.pools)
}

fn snapshot_from_pools(pools: Vec<AcpQuotaPool>) -> QuotaSnapshot {
    QuotaSnapshot {
        pools: pools.into_iter().map(convert_pool).collect(),
    }
}

fn convert_pool(pool: AcpQuotaPool) -> QuotaPool {
    QuotaPool {
        pool_id: pool.pool_id.to_string(),
        label: pool.label,
        description: pool.description,
        state: pool.state.map(convert_pool_state),
        meters: pool.meters.into_iter().map(convert_meter).collect(),
    }
}

fn convert_pool_state(state: AcpQuotaPoolState) -> QuotaPoolState {
    match state {
        AcpQuotaPoolState::Available => QuotaPoolState::Available,
        AcpQuotaPoolState::Exhausted => QuotaPoolState::Exhausted,
        // ACP requires treating unknown pool states as unavailable.
        AcpQuotaPoolState::Unavailable | AcpQuotaPoolState::Other(_) | _ => {
            QuotaPoolState::Unavailable
        }
    }
}

fn convert_meter(meter: AcpQuotaMeter) -> QuotaMeter {
    QuotaMeter {
        meter_id: meter.meter_id.to_string(),
        label: meter.label,
        used_percent: meter.used_percent,
        used: meter.used,
        limit: meter.limit,
        remaining: meter.remaining,
        unit: meter.unit,
        window: meter.window,
        resets_at: meter.resets_at,
        status: meter.status.map(convert_meter_status),
    }
}

fn convert_meter_status(status: AcpQuotaMeterStatus) -> QuotaMeterStatus {
    match status {
        AcpQuotaMeterStatus::Ok => QuotaMeterStatus::Ok,
        AcpQuotaMeterStatus::Warning => QuotaMeterStatus::Warning,
        AcpQuotaMeterStatus::Exceeded => QuotaMeterStatus::Exceeded,
        AcpQuotaMeterStatus::Other(value) => QuotaMeterStatus::Other(value),
        other => QuotaMeterStatus::Other(format!("{other:?}")),
    }
}

/// Fetches a quota snapshot when the agent advertises the `quota` capability.
///
/// Returns `Ok(None)` when the agent does not support quota reporting.
pub(crate) async fn fetch_quota_if_supported(
    connection: &ConnectionTo<Agent>,
    initialize: &InitializeResponse,
    display_name: &str,
    timeout_duration: Duration,
) -> Result<Option<QuotaSnapshot>> {
    if initialize.agent_capabilities.quota.is_none() {
        return Ok(None);
    }
    let response = send_request_raw(
        connection,
        QuotaStatusRequest::new(),
        timeout_duration,
        || format!("{display_name} quota status timed out"),
    )
    .await?
    .with_context(|| format!("could not read {display_name} quota status"))?;
    Ok(Some(snapshot_from_response(response)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_acp_snapshot_preserving_optional_fields() {
        let meter = AcpQuotaMeter::new("five_hour")
            .label("5-hour limit".to_owned())
            .used_percent(42.5)
            .window("PT5H".to_owned())
            .resets_at("2026-12-11T18:00:00Z".to_owned())
            .status(AcpQuotaMeterStatus::Warning);
        let pool = AcpQuotaPool::new("plan", vec![meter])
            .label("Plan usage".to_owned())
            .state(AcpQuotaPoolState::Available);
        let unknown_state_pool = AcpQuotaPool::new("custom", Vec::new())
            .description("Disabled by policy".to_owned())
            .state(AcpQuotaPoolState::Other("future_state".to_owned()));

        let snapshot =
            snapshot_from_response(QuotaStatusResponse::new(vec![pool, unknown_state_pool]));

        assert_eq!(snapshot.pools.len(), 2);
        assert_eq!(snapshot.pools[0].pool_id, "plan");
        assert_eq!(snapshot.pools[0].label.as_deref(), Some("Plan usage"));
        assert_eq!(snapshot.pools[0].state, Some(QuotaPoolState::Available));
        let converted = &snapshot.pools[0].meters[0];
        assert_eq!(converted.meter_id, "five_hour");
        assert_eq!(converted.used_percent, Some(42.5));
        assert_eq!(converted.used, None);
        assert_eq!(converted.limit, None);
        assert_eq!(converted.remaining, None);
        assert_eq!(converted.unit, None);
        assert_eq!(converted.window.as_deref(), Some("PT5H"));
        assert_eq!(converted.resets_at.as_deref(), Some("2026-12-11T18:00:00Z"));
        assert_eq!(converted.status, Some(QuotaMeterStatus::Warning));

        assert_eq!(snapshot.pools[1].state, Some(QuotaPoolState::Unavailable));
        assert_eq!(
            snapshot.pools[1].description.as_deref(),
            Some("Disabled by policy")
        );
    }
}
