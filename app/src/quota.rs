use std::{collections::HashMap, time::Duration};

use futures_util::future::join_all;
use t2code_harness::{HarnessError, HarnessId, HarnessSet, QuotaSnapshot};

/// Current quota fetch status for a single harness.
#[derive(Debug, Clone, PartialEq)]
pub enum HarnessQuotaState {
    Unsupported,
    Available(QuotaSnapshot),
    Error(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HarnessQuotaEntry {
    pub state: Option<HarnessQuotaState>,
    pub loading: bool,
}

impl HarnessQuotaEntry {
    pub fn snapshot(&self) -> Option<&QuotaSnapshot> {
        match &self.state {
            Some(HarnessQuotaState::Available(snapshot)) => Some(snapshot),
            _ => None,
        }
    }
}

pub struct HarnessQuotaResult {
    pub harness_id: HarnessId,
    pub harness_name: String,
    pub result: anyhow::Result<Option<QuotaSnapshot>>,
}

#[derive(Default)]
pub struct Quotas {
    entries: HashMap<HarnessId, HarnessQuotaEntry>,
}

impl Quotas {
    pub fn get(&self, harness_id: &HarnessId) -> Option<&HarnessQuotaEntry> {
        self.entries.get(harness_id)
    }

    pub fn snapshot(&self, harness_id: &HarnessId) -> Option<&QuotaSnapshot> {
        self.entries
            .get(harness_id)
            .and_then(HarnessQuotaEntry::snapshot)
    }

    pub fn any_loading(&self) -> bool {
        self.entries.values().any(|entry| entry.loading)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn mark_loading(&mut self, harness_ids: impl IntoIterator<Item = HarnessId>) {
        for harness_id in harness_ids {
            self.entries.entry(harness_id).or_default().loading = true;
        }
    }

    pub fn record_snapshot(&mut self, harness_id: HarnessId, snapshot: QuotaSnapshot) {
        let entry = self.entries.entry(harness_id).or_default();
        entry.loading = false;
        entry.state = Some(HarnessQuotaState::Available(snapshot));
    }

    pub fn apply_results(&mut self, results: Vec<HarnessQuotaResult>) {
        for item in results {
            let entry = self.entries.entry(item.harness_id).or_default();
            entry.loading = false;
            match item.result {
                Ok(Some(snapshot)) => {
                    // Keep a previously pushed non-empty snapshot if a pre-session probe returns empty.
                    let preserve_existing = snapshot.pools.is_empty()
                        && matches!(
                            &entry.state,
                            Some(HarnessQuotaState::Available(existing)) if !existing.pools.is_empty()
                        );
                    if !preserve_existing {
                        entry.state = Some(HarnessQuotaState::Available(snapshot));
                    }
                }
                Ok(None) => {
                    entry.state = Some(HarnessQuotaState::Unsupported);
                }
                Err(error) if HarnessError::is_not_installed(&error) => {
                    entry.state = Some(HarnessQuotaState::Unsupported);
                }
                Err(error) => {
                    entry.state = Some(HarnessQuotaState::Error(format!("{error:#}")));
                }
            }
        }
    }

    /// Formats a `QuotaExceeded` error using cached pool/meter labels when available.
    pub fn format_exceeded_error(
        &self,
        harness_id: Option<&HarnessId>,
        message: &str,
        pool_id: Option<&str>,
        meter_id: Option<&str>,
        resets_at: Option<&str>,
    ) -> String {
        let matched_label = harness_id
            .and_then(|id| self.snapshot(id))
            .and_then(|snapshot| {
                let pool =
                    pool_id.and_then(|pid| snapshot.pools.iter().find(|pool| pool.pool_id == pid));
                let meter = pool.and_then(|pool| {
                    meter_id.and_then(|mid| pool.meters.iter().find(|meter| meter.meter_id == mid))
                });
                meter
                    .and_then(|meter| meter.label.as_deref())
                    .or_else(|| pool.and_then(|pool| pool.label.as_deref()))
            });

        let base = if let Some(label) = matched_label
            && (message.trim().is_empty() || message.eq_ignore_ascii_case("quota exceeded"))
        {
            format!("{label} reached")
        } else if message.trim().is_empty() {
            "Quota exceeded".to_owned()
        } else {
            message.trim().to_owned()
        };

        match resets_at.filter(|value| !value.trim().is_empty()) {
            Some(resets_at) => format!("Quota exceeded: {base} (resets at {resets_at})"),
            None => {
                if base.to_ascii_lowercase().contains("quota") {
                    base
                } else {
                    format!("Quota exceeded: {base}")
                }
            }
        }
    }
}

/// Fetches account quota snapshots from every registered harness in parallel.
pub async fn fetch_harness_quotas(
    harnesses: &(impl HarnessSet + ?Sized),
    timeout: Option<Duration>,
) -> Vec<HarnessQuotaResult> {
    join_all(harnesses.harnesses().into_iter().map(|harness| async move {
        let harness_id = HarnessId::from(harness.id());
        let harness_name = harness.display_name().to_owned();
        let result = match timeout {
            Some(duration) => tokio::time::timeout(duration, harness.quota_status())
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("quota status timed out"))),
            None => harness.quota_status().await,
        };
        HarnessQuotaResult {
            harness_id,
            harness_name,
            result,
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use t2code_harness::{QuotaMeter, QuotaPool};

    fn sample_snapshot() -> QuotaSnapshot {
        QuotaSnapshot {
            pools: vec![QuotaPool {
                pool_id: "plan".to_owned(),
                label: Some("Plan usage".to_owned()),
                description: None,
                state: None,
                meters: vec![QuotaMeter {
                    meter_id: "five_hour".to_owned(),
                    label: Some("5-hour limit".to_owned()),
                    used_percent: Some(100.0),
                    used: None,
                    limit: None,
                    remaining: None,
                    unit: None,
                    window: Some("PT5H".to_owned()),
                    resets_at: Some("2026-12-11T18:00:00Z".to_owned()),
                    status: None,
                }],
            }],
        }
    }

    #[test]
    fn preserves_existing_snapshot_when_probe_returns_empty() {
        let mut quotas = Quotas::default();
        let id = HarnessId::from("agent");
        quotas.record_snapshot(id.clone(), sample_snapshot());

        quotas.apply_results(vec![HarnessQuotaResult {
            harness_id: id.clone(),
            harness_name: "Agent".to_owned(),
            result: Ok(Some(QuotaSnapshot::default())),
        }]);

        assert_eq!(quotas.snapshot(&id).unwrap().pools.len(), 1);
    }

    #[test]
    fn formats_exceeded_error_using_cached_meter_label() {
        let mut quotas = Quotas::default();
        let id = HarnessId::from("agent");
        quotas.record_snapshot(id.clone(), sample_snapshot());

        let formatted = quotas.format_exceeded_error(
            Some(&id),
            "Quota exceeded",
            Some("plan"),
            Some("five_hour"),
            Some("2026-12-11T18:00:00Z"),
        );
        assert_eq!(
            formatted,
            "Quota exceeded: 5-hour limit reached (resets at 2026-12-11T18:00:00Z)"
        );
    }
}
