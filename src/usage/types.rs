//! Usage payload types. `skip_serializing_if` mirrors JSON.stringify dropping
//! `undefined` fields; numbers print as integers when they are integral, as
//! JavaScript does (`38`, not `38.0`).

use std::collections::HashSet;

use serde::{Deserialize, Serialize, Serializer};

/// Serialize an `f64` the way `JSON.stringify` prints a JS number.
pub fn js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// [`js_number`] for an optional number (`null` when absent).
pub fn js_number_opt<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) => js_number(v, serializer),
        None => serializer.serialize_none(),
    }
}

/// Provider health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum UsageProviderStatus {
    /// Reading succeeded.
    #[serde(rename = "ok")]
    Ok,
    /// The feed reports no configuration for this provider.
    #[serde(rename = "not-configured")]
    NotConfigured,
    /// The reading failed.
    #[serde(rename = "error")]
    Error,
}

/// Unit of a metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetricUnit {
    /// US dollars.
    Usd,
    /// Credits.
    Credits,
    /// A count.
    Count,
    /// A percentage.
    Percent,
}

/// One quota reading.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageMetric {
    /// Label.
    pub label: String,
    /// Value.
    #[serde(serialize_with = "js_number")]
    pub value: f64,
    /// Unit.
    pub unit: MetricUnit,
    /// Rolling-window reset (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Window start (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<String>,
    /// Window length in seconds.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "js_number_opt")]
    pub window_seconds: Option<f64>,
}

impl UsageMetric {
    /// A metric with no window information.
    pub fn plain(label: &str, value: f64, unit: MetricUnit) -> Self {
        Self { label: label.to_string(), value, unit, resets_at: None, starts_at: None, window_seconds: None }
    }
}

/// One provider.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageProvider {
    /// Provider id.
    pub id: String,
    /// Label.
    pub label: String,
    /// Status.
    pub status: UsageProviderStatus,
    /// Scope.
    pub scope: String,
    /// Note.
    pub note: String,
    /// Readings.
    pub metrics: Vec<UsageMetric>,
}

impl UsageProvider {
    /// Percent metrics that are totals. "Weekly · Chat" is a share of
    /// "Weekly"; only totals say what is left.
    pub fn percent_totals(&self) -> Vec<&UsageMetric> {
        let metrics: Vec<_> = self.metrics.iter().filter(|m| m.unit == MetricUnit::Percent).collect();
        let labels: HashSet<&str> = metrics.iter().map(|m| m.label.as_str()).collect();
        metrics
            .iter()
            .filter(|m| m.label.rsplit_once(" · ").is_none_or(|(parent, _)| !labels.contains(parent)))
            .copied()
            .collect()
    }
}

/// The `/api/usage` body.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePayload {
    /// When the readings were taken.
    pub refreshed_at: String,
    /// Cache lifetime hint.
    pub cache_seconds: u32,
    /// Providers.
    pub providers: Vec<UsageProvider>,
}
