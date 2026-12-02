//! `GET /api/gx10/system`: fresh host utilization proxied from the
//! tailnet-only activity service (`gx10-system.ts`). buzz-ui ran `curl`; this
//! uses an HTTP client with the same 5 s limit, so error text differs.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::usage::types::js_number_opt;

/// Samples older than this are stale.
const STALE_MS: i64 = 15_000;

/// Host utilization.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Gx10SystemActivity {
    /// Fresh, error-free sample.
    pub ok: bool,
    /// CPU percent, 0-100.
    #[serde(serialize_with = "js_number_opt")]
    pub cpu_percent: Option<f64>,
    /// GPU percent, 0-100.
    #[serde(serialize_with = "js_number_opt")]
    pub gpu_percent: Option<f64>,
    /// When the sample was collected.
    pub collected_at: Option<String>,
    /// Older than 15 s or undated.
    pub stale: bool,
    /// Error text.
    pub error: Option<String>,
}

impl Gx10SystemActivity {
    /// The "could not read it" result.
    pub fn unavailable(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            cpu_percent: None,
            gpu_percent: None,
            collected_at: None,
            stale: true,
            error: Some(error.into()),
        }
    }
}

fn percent(value: Option<&Value>) -> Option<f64> {
    let n = value?.as_f64().filter(|n| n.is_finite())?;
    Some(n.clamp(0.0, 100.0))
}

/// Interpret the activity service's JSON (`parseGx10SystemActivity`).
pub fn parse_gx10_system_activity(raw: &Value, now_ms: i64) -> Gx10SystemActivity {
    let collected_at = raw.get("collectedAt").and_then(Value::as_str).map(str::to_string);
    let collected_ms = collected_at.as_deref().and_then(crate::jstime::parse_ms);
    let stale = collected_ms.is_none_or(|ms| now_ms - ms > STALE_MS);
    let error = raw.get("error").and_then(Value::as_str).map(str::to_string);
    let ok = raw.get("ok") == Some(&Value::Bool(true)) && !stale && error.as_deref().is_none_or(str::is_empty);
    Gx10SystemActivity {
        ok,
        cpu_percent: percent(raw.get("cpuPercent")),
        gpu_percent: percent(raw.get("gpuPercent")),
        collected_at,
        stale,
        error,
    }
}

/// Read fresh activity from the service at `ui_base_url`.
pub async fn get_gx10_system_activity(ui_base_url: &str, now_ms: i64) -> Gx10SystemActivity {
    let base = ui_base_url.trim_end_matches('/');
    if base.is_empty() {
        return Gx10SystemActivity::unavailable("ui activity unavailable: HIVE_UI_BASE_URL is not set");
    }
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(5)).build() {
        Ok(client) => client,
        Err(error) => return Gx10SystemActivity::unavailable(error.to_string()),
    };
    let response = match client.get(format!("{base}/api/gx10/activity")).send().await {
        Ok(response) => response,
        Err(error) => return Gx10SystemActivity::unavailable(error.without_url().to_string()),
    };
    if !response.status().is_success() {
        return Gx10SystemActivity::unavailable(format!("ui activity returned HTTP {}", response.status().as_u16()));
    }
    match response.json::<Value>().await {
        Ok(raw) => parse_gx10_system_activity(&raw, now_ms),
        Err(_) => Gx10SystemActivity::unavailable("ui activity returned invalid JSON"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> i64 {
        crate::jstime::parse_ms("2026-08-29T12:00:10Z").unwrap_or_default()
    }

    #[test]
    fn accepts_fresh_utilization_and_clamps_percentages() {
        let parsed = parse_gx10_system_activity(
            &json!({"ok": true, "cpuPercent": -2, "gpuPercent": 104, "collectedAt": "2026-08-29T12:00:05Z", "error": null}),
            now(),
        );
        assert_eq!(
            serde_json::to_value(&parsed).ok(),
            Some(json!({
                "ok": true, "cpuPercent": 0, "gpuPercent": 100,
                "collectedAt": "2026-08-29T12:00:05Z", "stale": false, "error": null
            }))
        );
    }

    #[test]
    fn marks_old_or_malformed_samples_unavailable() {
        let old = parse_gx10_system_activity(&json!({"ok": true, "collectedAt": "2026-08-29T11:59:00Z"}), now());
        assert!(!old.ok);
        assert!(parse_gx10_system_activity(&json!({"ok": true}), now()).stale);
    }

    #[test]
    fn an_error_string_makes_the_sample_not_ok() {
        let parsed = parse_gx10_system_activity(
            &json!({"ok": true, "collectedAt": "2026-08-29T12:00:09Z", "error": "nvidia-smi failed"}),
            now(),
        );
        assert!(!parsed.ok && !parsed.stale);
    }

    #[tokio::test]
    async fn an_unset_base_url_is_an_unavailable_result() {
        let result = get_gx10_system_activity("", 0).await;
        assert!(!result.ok && result.stale && result.collected_at.is_none());
    }
}
