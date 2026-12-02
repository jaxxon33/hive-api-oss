//! Reading `/api/usage` from a Quota Monitor helper instead of polling the
//! providers here. One poller per account avoids doubled provider calls, and
//! each Hive owner points at their own helper with their own subscriptions.

use serde_json::Value;

use super::types::*;

/// Convert a helper payload into hive-api's providers. Unknown statuses and
/// metrics whose unit Hive's apps do not know are dropped, so the existing
/// `/api/usage` shape is unchanged.
pub fn providers_from_source(body: &Value) -> Option<Vec<UsageProvider>> {
    let providers = body.get("providers")?.as_array()?;
    Some(
        providers
            .iter()
            .filter_map(|p| {
                let text = |key: &str| p.get(key).and_then(Value::as_str).map(ToString::to_string);
                let status = match p.get("status").and_then(Value::as_str)? {
                    "ok" => UsageProviderStatus::Ok,
                    "error" => UsageProviderStatus::Error,
                    "not_configured" | "not-configured" => UsageProviderStatus::NotConfigured,
                    _ => return None,
                };
                let metrics = p
                    .get("metrics")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(metric_from_source).collect())
                    .unwrap_or_default();
                Some(UsageProvider {
                    id: text("id").filter(|s| !s.is_empty())?,
                    label: text("label").unwrap_or_default(),
                    status,
                    scope: text("scope").unwrap_or_default(),
                    note: text("note").unwrap_or_default(),
                    metrics,
                })
            })
            .collect(),
    )
}

fn metric_from_source(m: &Value) -> Option<UsageMetric> {
    let unit = match m.get("unit").and_then(Value::as_str)? {
        "usd" => MetricUnit::Usd,
        "credits" => MetricUnit::Credits,
        "count" => MetricUnit::Count,
        "percent" => MetricUnit::Percent,
        _ => return None,
    };
    let text = |key: &str| m.get(key).and_then(Value::as_str).map(ToString::to_string);
    Some(UsageMetric {
        label: text("label")?,
        value: m.get("value").and_then(Value::as_f64).filter(|v| v.is_finite())?,
        unit,
        resets_at: text("resetsAt"),
        starts_at: text("startsAt"),
        window_seconds: m.get("windowSeconds").and_then(Value::as_f64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_helper_statuses_and_drops_unknown_units() {
        let providers = providers_from_source(&json!({
            "refreshedAt": "2026-11-23T05:50:00Z",
            "providers": [
                {"id": "claude-code", "label": "Claude Code", "status": "ok", "scope": "Pro", "note": "n",
                 "renewal": {"date": "2026-12-01"},
                 "metrics": [
                    {"label": "5h window", "value": 31, "unit": "percent", "resetsAt": "2026-11-23T08:40:00Z", "windowSeconds": 18000},
                    {"label": "Banked reset", "value": 10, "unit": "Dec"}
                 ]},
                {"id": "openrouter", "label": "OpenRouter", "status": "not_configured", "scope": "s", "note": "", "metrics": []},
                {"id": "odd", "label": "Odd", "status": "sleeping", "scope": "", "note": "", "metrics": []},
                {"label": "no id", "status": "ok"}
            ]
        }))
        .expect("providers");
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].status, UsageProviderStatus::Ok);
        assert_eq!(providers[0].metrics.len(), 1);
        assert_eq!(providers[0].metrics[0].window_seconds, Some(18000.0));
        assert_eq!(providers[0].metrics[0].resets_at.as_deref(), Some("2026-11-23T08:40:00Z"));
        assert_eq!(providers[1].status, UsageProviderStatus::NotConfigured);
        assert!(providers_from_source(&json!({"error": "unauthorized"})).is_none());
    }
}
