/// Account-level quota snapshot reported by a harness.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuotaSnapshot {
    pub pools: Vec<QuotaPool>,
}

/// An allowance that usage counts against (for example, plan usage or extra usage).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaPool {
    pub pool_id: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub state: Option<QuotaPoolState>,
    pub meters: Vec<QuotaMeter>,
}

/// Whether a quota pool can currently be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaPoolState {
    Available,
    Exhausted,
    Unavailable,
}

/// One measurement of a quota pool (for example, a rolling window or spend cap).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaMeter {
    pub meter_id: String,
    pub label: Option<String>,
    pub used_percent: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    pub unit: Option<String>,
    /// ISO 8601 duration string (for example, `PT5H` or `P7D`).
    pub window: Option<String>,
    /// RFC 3339 timestamp of when the window resets.
    pub resets_at: Option<String>,
    pub status: Option<QuotaMeterStatus>,
}

/// How close a meter is to its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaMeterStatus {
    Ok,
    Warning,
    Exceeded,
    Other(String),
}
