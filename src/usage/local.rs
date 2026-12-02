//! Credential readers and pure parsers for provider responses.

use std::path::Path;

use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::Value;

use super::types::{MetricUnit, UsageMetric, GROK_BOT_WEEKLY_LABEL};
use crate::jstime::{iso_ms, parse_ms};

/// Claude Code OAuth credentials.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeOAuth {
    /// Access token.
    pub access_token: String,
    /// Expiry (epoch ms).
    pub expires_at: Option<f64>,
    /// Subscription type.
    pub subscription_type: Option<String>,
}

/// Antigravity CLI OAuth credentials.
#[derive(Debug, Clone, PartialEq)]
pub struct AntigravityAuth {
    /// Access token.
    pub access_token: String,
    /// Expiry (epoch ms).
    pub expires_at: Option<f64>,
}

/// Codex CLI credentials.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexAuth {
    /// Access token.
    pub access_token: String,
    /// ChatGPT account id.
    pub account_id: Option<String>,
    /// Expiry (epoch ms), from the JWT.
    pub expires_at: Option<f64>,
}

/// `Number(value)` finite-or-nothing, with JavaScript's coercions.
pub fn read_number(value: Option<&Value>) -> Option<f64> {
    let parsed = match value? {
        Value::Number(n) => n.as_f64()?,
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().ok()?
            }
        }
        _ => return None,
    };
    parsed.is_finite().then_some(parsed)
}

fn record(value: Option<&Value>) -> &serde_json::Map<String, Value> {
    static EMPTY: std::sync::OnceLock<serde_json::Map<String, Value>> = std::sync::OnceLock::new();
    match value {
        Some(Value::Object(map)) => map,
        _ => EMPTY.get_or_init(serde_json::Map::new),
    }
}

fn epoch_ms_to_iso(value: Option<&Value>) -> Option<String> {
    read_number(value).filter(|ms| *ms > 0.0).map(|ms| iso_ms(ms as i64))
}

fn text_of(value: Option<&Value>) -> String {
    crate::triage::store::js_string(value)
}

// ---- Claude Code --------------------------------------------------------

/// Read `~/.claude/.credentials.json`.
pub fn read_claude_oauth(home: &Path) -> Option<ClaudeOAuth> {
    let content = std::fs::read_to_string(home.join(".claude/.credentials.json")).ok()?;
    parse_claude_credentials(&content)
}

/// Parse the Claude credentials file.
pub fn parse_claude_credentials(content: &str) -> Option<ClaudeOAuth> {
    let parsed: Value = serde_json::from_str(content).ok()?;
    let oauth = record(parsed.get("claudeAiOauth"));
    let access_token = oauth.get("accessToken").and_then(Value::as_str).unwrap_or("");
    if access_token.is_empty() {
        return None;
    }
    Some(ClaudeOAuth {
        access_token: access_token.to_string(),
        expires_at: read_number(oauth.get("expiresAt")),
        subscription_type: oauth.get("subscriptionType").and_then(Value::as_str).map(str::to_string),
    })
}

/// Has the Claude token expired?
pub fn is_expired(oauth: &ClaudeOAuth, now: f64) -> bool {
    oauth.expires_at.is_some_and(|at| now >= at)
}

fn push_window(metrics: &mut Vec<UsageMetric>, label: &str, raw: Option<&Value>, window_seconds: f64) {
    let window = record(raw);
    let Some(utilization) = read_number(window.get("utilization")) else {
        return;
    };
    metrics.push(UsageMetric {
        label: label.to_string(),
        value: utilization,
        unit: MetricUnit::Percent,
        resets_at: window.get("resets_at").and_then(Value::as_str).map(str::to_string),
        starts_at: None,
        window_seconds: Some(window_seconds),
    });
}

/// Claude OAuth usage windows (null sub-windows are skipped).
pub fn parse_claude_usage(input: &Value) -> Vec<UsageMetric> {
    let data = record(Some(input));
    let week = 7.0 * 24.0 * 3600.0;
    let mut metrics = Vec::new();
    push_window(&mut metrics, "5h window", data.get("five_hour"), 5.0 * 3600.0);
    push_window(&mut metrics, "Weekly", data.get("seven_day"), week);
    push_window(&mut metrics, "Weekly · Opus", data.get("seven_day_opus"), week);
    push_window(&mut metrics, "Weekly · Sonnet", data.get("seven_day_sonnet"), week);
    metrics
}

/// Claude plan from the profile payload.
pub fn parse_claude_plan(input: &Value) -> Option<String> {
    let account = record(record(Some(input)).get("account"));
    if account.get("has_claude_max") == Some(&Value::Bool(true)) {
        return Some("Max".into());
    }
    if account.get("has_claude_pro") == Some(&Value::Bool(true)) {
        return Some("Pro".into());
    }
    None
}

// ---- Codex ---------------------------------------------------------------

/// Read `~/.codex/auth.json`.
pub fn read_codex_auth(home: &Path) -> Option<CodexAuth> {
    let content = std::fs::read_to_string(home.join(".codex/auth.json")).ok()?;
    parse_codex_auth_file(&content)
}

/// Parse the Codex auth file.
pub fn parse_codex_auth_file(content: &str) -> Option<CodexAuth> {
    let parsed: Value = serde_json::from_str(content).ok()?;
    let tokens = record(parsed.get("tokens"));
    let access_token = tokens.get("access_token").and_then(Value::as_str).unwrap_or("");
    if access_token.is_empty() {
        return None;
    }
    Some(CodexAuth {
        access_token: access_token.to_string(),
        account_id: tokens.get("account_id").and_then(Value::as_str).map(str::to_string),
        expires_at: jwt_expiry_ms(access_token),
    })
}

fn jwt_expiry_ms(jwt: &str) -> Option<f64> {
    let payload = jwt.split('.').nth(1)?;
    let trimmed = payload.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD.decode(trimmed).or_else(|_| STANDARD_NO_PAD.decode(trimmed)).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    read_number(parsed.get("exp")).map(|exp| exp * 1000.0)
}

fn window_label(minutes: f64) -> String {
    let week = 60.0 * 24.0 * 7.0;
    let day = 60.0 * 24.0;
    if minutes % week == 0.0 {
        format!("{}wk window", minutes / week)
    } else if minutes % day == 0.0 {
        format!("{}d window", minutes / day)
    } else if minutes % 60.0 == 0.0 {
        format!("{}h window", minutes / 60.0)
    } else {
        format!("{}m window", minutes.round())
    }
}

fn push_codex_window(metrics: &mut Vec<UsageMetric>, raw: Option<&Value>, now: f64) {
    let window = record(raw);
    let Some(used) = read_number(window.get("used_percent")) else {
        return;
    };
    let seconds = read_number(window.get("limit_window_seconds"));
    let label = seconds.map_or_else(|| "Window".to_string(), |s| window_label(s / 60.0));
    let resets_at = match (read_number(window.get("reset_after_seconds")), read_number(window.get("reset_at"))) {
        (Some(after), _) => Some(iso_ms((now + after * 1000.0) as i64)),
        (None, Some(at)) => Some(iso_ms((at * 1000.0) as i64)),
        (None, None) => None,
    };
    metrics.push(UsageMetric {
        label,
        value: used,
        unit: MetricUnit::Percent,
        resets_at,
        starts_at: None,
        window_seconds: seconds,
    });
}

/// Codex `wham/usage` windows.
pub fn parse_codex_usage(input: &Value, now: f64) -> Vec<UsageMetric> {
    let limit = record(record(Some(input)).get("rate_limit"));
    let mut metrics = Vec::new();
    push_codex_window(&mut metrics, limit.get("primary_window"), now);
    push_codex_window(&mut metrics, limit.get("secondary_window"), now);
    metrics
}

/// Codex plan, capitalised.
pub fn parse_codex_plan(input: &Value) -> Option<String> {
    let plan = record(Some(input)).get("plan_type")?.as_str()?;
    let mut chars = plan.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().collect::<String>() + chars.as_str())
}

// ---- Cursor --------------------------------------------------------------

/// Read `~/.config/cursor/auth.json`.
pub fn read_cursor_token(home: &Path) -> Option<String> {
    let content = std::fs::read_to_string(home.join(".config/cursor/auth.json")).ok()?;
    parse_cursor_auth_file(&content)
}

/// Parse the Cursor auth file.
pub fn parse_cursor_auth_file(content: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(content).ok()?;
    parsed.get("accessToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string)
}

/// Cursor plan name.
pub fn parse_cursor_plan(plan_info: &Value) -> Option<String> {
    record(record(Some(plan_info)).get("planInfo"))
        .get("planName")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
}

fn cursor_remaining_cents(usage: &serde_json::Map<String, Value>) -> Option<f64> {
    if let Some(remaining) = read_number(usage.get("remaining")) {
        return Some(remaining);
    }
    let limit = read_number(usage.get("limit"))?;
    let included = read_number(usage.get("includedSpend"))?;
    Some(limit - included)
}

/// Cursor `GetCurrentPeriodUsage` → "Cursor Models" / "Other Models" bars.
pub fn parse_cursor_usage(period: &Value) -> Vec<UsageMetric> {
    let data = record(Some(period));
    let usage = record(data.get("planUsage"));
    let starts_at = epoch_ms_to_iso(data.get("billingCycleStart"));
    let resets_at = epoch_ms_to_iso(data.get("billingCycleEnd"));
    let start = read_number(data.get("billingCycleStart"));
    let end = read_number(data.get("billingCycleEnd"));
    let window_seconds = match (start, end) {
        (Some(s), Some(e)) if e > s => Some(((e - s) / 1000.0).round()),
        _ => None,
    };
    let mut metrics = Vec::new();
    let mut push_percent = |label: &str, value: f64| {
        metrics.push(UsageMetric {
            label: label.to_string(),
            value: value.min(100.0),
            unit: MetricUnit::Percent,
            resets_at: resets_at.clone(),
            starts_at: starts_at.clone(),
            window_seconds,
        });
    };
    let auto = read_number(usage.get("autoPercentUsed"));
    let api = read_number(usage.get("apiPercentUsed"));
    if let Some(auto) = auto {
        push_percent("Cursor Models", auto);
    }
    if let Some(api) = api {
        push_percent("Other Models", api);
    }
    if auto.is_none() && api.is_none() {
        if let Some(total) = read_number(usage.get("totalPercentUsed")) {
            push_percent("Included usage", total);
        }
    }
    if let Some(remaining) = cursor_remaining_cents(usage) {
        metrics.push(UsageMetric {
            label: "Included remaining".into(),
            value: remaining.max(0.0) / 100.0,
            unit: MetricUnit::Usd,
            resets_at: resets_at.clone(),
            starts_at: None,
            window_seconds: None,
        });
    }
    metrics
}

/// Totals over Grok Bot usage events.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GrokBotUsageSummary {
    /// Events counted.
    pub event_count: f64,
    /// Model cost, cents.
    pub model_cost_cents: f64,
    /// Included-plan charge, cents.
    pub included_plan_cents: f64,
}

/// Sum a batch of Grok Bot usage events.
pub fn summarize_grok_bot_usage_events(events: &[Value]) -> GrokBotUsageSummary {
    let mut summary = GrokBotUsageSummary { event_count: events.len() as f64, ..Default::default() };
    for raw in events {
        let event = record(Some(raw));
        summary.model_cost_cents += read_number(record(event.get("tokenUsage")).get("totalCents")).unwrap_or(0.0);
        summary.included_plan_cents += read_number(event.get("chargedCents")).unwrap_or(0.0);
    }
    summary
}

/// The Grok Bot spending-ledger metrics.
pub fn parse_grok_bot_metrics(
    summary: &GrokBotUsageSummary,
    starts_at: Option<String>,
    ends_at: Option<String>,
) -> Vec<UsageMetric> {
    let period = |label: &str, value: f64, unit: MetricUnit| UsageMetric {
        label: label.to_string(),
        value,
        unit,
        resets_at: ends_at.clone(),
        starts_at: starts_at.clone(),
        window_seconds: None,
    };
    vec![
        period("Events", summary.event_count, MetricUnit::Count),
        period("Model-cost equivalent", summary.model_cost_cents / 100.0, MetricUnit::Usd),
        period("Included-plan usage", summary.included_plan_cents / 100.0, MetricUnit::Usd),
    ]
}

/// Grok Bot's weekly included-usage meter (`GetSandUsageStatus`). Proto3 JSON
/// omits zero/false fields, so a missing `usagePercent` is 0% and a missing
/// `hasAvailableUsage` means the pool is exhausted.
pub fn parse_grok_bot_weekly_usage(status: &Value) -> Option<UsageMetric> {
    let data = record(Some(status));
    if data.get("hasNonZeroIncludedLimit") != Some(&Value::Bool(true)) {
        return None;
    }
    let start_ms = parse_ms(&text_of(data.get("currentPeriodStart")));
    let reset_ms = parse_ms(&text_of(data.get("nextResetTimestampUtc")))?;
    let used = if data.get("hasAvailableUsage") == Some(&Value::Bool(true)) {
        read_number(data.get("usagePercent")).unwrap_or(0.0)
    } else {
        100.0
    };
    let mut metric = UsageMetric {
        label: GROK_BOT_WEEKLY_LABEL.to_string(),
        value: used.clamp(0.0, 100.0),
        unit: MetricUnit::Percent,
        resets_at: Some(iso_ms(reset_ms)),
        starts_at: None,
        window_seconds: None,
    };
    if let Some(start) = start_ms.filter(|start| reset_ms > *start) {
        metric.starts_at = Some(iso_ms(start));
        metric.window_seconds = Some(((reset_ms - start) as f64 / 1000.0).round());
    }
    Some(metric)
}

// ---- OpenRouter ------------------------------------------------------------

/// OpenRouter `/api/v1/key` response → USD metrics.
pub fn parse_openrouter_key(input: &Value) -> Vec<UsageMetric> {
    let data = record(Some(input));
    let usd = |label: &str, value: f64| UsageMetric::plain(label, value, MetricUnit::Usd);
    let daily = read_number(data.get("usage_daily"));
    let weekly = read_number(data.get("usage_weekly"));
    let monthly = read_number(data.get("usage_monthly"));
    let total = read_number(data.get("usage"));
    let limit = read_number(data.get("limit"));
    let limit_remaining = read_number(data.get("limit_remaining"));
    let is_free_tier = data.get("is_free_tier") == Some(&Value::Bool(true));
    let mut metrics = Vec::new();
    if let Some(v) = daily {
        metrics.push(usd("Daily usage", v));
    }
    if let Some(v) = weekly {
        metrics.push(usd("Weekly usage", v));
    }
    if let Some(v) = monthly {
        metrics.push(usd("Monthly usage", v));
    }
    if let Some(v) = total.filter(|v| *v > 0.0) {
        metrics.push(usd("Total usage", v));
    }
    if is_free_tier {
        match limit_remaining.filter(|v| *v > 0.0) {
            Some(v) => metrics.push(usd("Free-tier credits remaining", v)),
            None => metrics.push(usd("Free-tier credits", 0.0)),
        }
    } else if let Some(limit) = limit.filter(|v| *v > 0.0) {
        let remaining = limit_remaining.unwrap_or_else(|| (limit - monthly.unwrap_or(0.0)).max(0.0));
        metrics.push(usd("Monthly budget remaining", remaining.max(0.0)));
    }
    metrics
}

const ANTIGRAVITY_BUCKETS: [&str; 3] = ["Gemini Pro", "Gemini Flash", "Claude / GPT"];
const ANTIGRAVITY_FIVE_HOUR_SECONDS: f64 = 18_000.0;
const ANTIGRAVITY_WEEKLY_SECONDS: f64 = 604_800.0;

/// Read the Antigravity OAuth token file (explicit override path or `$HOME/.gemini/antigravity-cli/antigravity-oauth-token`).
pub fn read_antigravity_auth(home: &Path, override_path: Option<&Path>) -> Option<AntigravityAuth> {
    let path = match override_path {
        Some(p) => p.to_path_buf(),
        None => home.join(".gemini").join("antigravity-cli").join("antigravity-oauth-token"),
    };
    let content = std::fs::read_to_string(path).ok()?;
    parse_antigravity_auth_file(&content)
}

/// Read the optional Antigravity default project id cache.
pub fn read_antigravity_project(home: &Path) -> Option<String> {
    let path = home.join(".gemini").join("antigravity-cli").join("cache").join("default_project_id.txt");
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Parse an Antigravity OAuth token JSON file.
pub fn parse_antigravity_auth_file(content: &str) -> Option<AntigravityAuth> {
    let parsed: Value = serde_json::from_str(content).ok()?;
    let root = record(Some(&parsed));
    let token_obj = record(root.get("token"));
    let access_token = token_obj
        .get("access_token")
        .or_else(|| root.get("access_token"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let expiry = token_obj
        .get("expiry")
        .or_else(|| root.get("expiry"))
        .and_then(Value::as_str)
        .and_then(parse_ms)
        .map(|ms| ms as f64);
    Some(AntigravityAuth { access_token, expires_at: expiry })
}

/// Whether the Antigravity access token has expired.
pub fn is_antigravity_expired(auth: &AntigravityAuth, now: f64) -> bool {
    auth.expires_at.is_some_and(|exp| now >= exp)
}

/// Derive a human-readable Antigravity subscription plan from `loadCodeAssist`.
pub fn parse_antigravity_plan(input: &Value) -> Option<String> {
    let body = record(Some(input));
    let paid = record(body.get("paidTier"));
    if let Some(name) = paid.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(name.to_string());
    }
    let current = record(body.get("currentTier"));
    if current.get("id").and_then(Value::as_str) == Some("free-tier") {
        return Some("Free".to_string());
    }
    current.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
}

fn antigravity_bucket(model_id: &str, display_name: &str) -> &'static str {
    let low = format!("{model_id} {display_name}").to_ascii_lowercase();
    if low.contains("gemini") {
        if low.contains("flash") {
            "Gemini Flash"
        } else {
            "Gemini Pro"
        }
    } else {
        "Claude / GPT"
    }
}

/// Parse Antigravity `fetchAvailableModels` into grouped model-pool quota meters.
pub fn parse_antigravity_usage(input: &Value, now_ms: f64) -> Vec<UsageMetric> {
    let models = record(record(Some(input)).get("models"));
    let mut buckets: std::collections::HashMap<&'static str, (f64, Option<i64>)> = std::collections::HashMap::new();
    for (model_id, raw_model) in models {
        let model = record(Some(raw_model));
        if model.get("isInternal").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(display_name) =
            model.get("displayName").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let quota = record(model.get("quotaInfo"));
        let Some(raw_remaining) = read_number(quota.get("remainingFraction")) else {
            continue;
        };
        let remaining = raw_remaining.clamp(0.0, 1.0);
        let reset_ms = quota.get("resetTime").and_then(Value::as_str).and_then(parse_ms);
        let bucket = antigravity_bucket(model_id, display_name);
        buckets
            .entry(bucket)
            .and_modify(|(min_rem, min_reset)| {
                if remaining < *min_rem {
                    *min_rem = remaining;
                }
                if let Some(r) = reset_ms {
                    if min_reset.is_none_or(|cur| r < cur) {
                        *min_reset = Some(r);
                    }
                }
            })
            .or_insert((remaining, reset_ms));
    }

    let mut metrics = Vec::new();
    for bucket in ANTIGRAVITY_BUCKETS {
        let Some(&(min_rem, min_reset)) = buckets.get(bucket) else {
            continue;
        };
        let used = ((1.0 - min_rem) * 1000.0).round() / 10.0;
        let (resets_at, window_seconds) = match min_reset {
            Some(reset_ms) => {
                let remaining_s = (reset_ms as f64 - now_ms) / 1000.0;
                let window = if remaining_s > ANTIGRAVITY_FIVE_HOUR_SECONDS + 900.0 {
                    ANTIGRAVITY_WEEKLY_SECONDS
                } else {
                    ANTIGRAVITY_FIVE_HOUR_SECONDS
                };
                (Some(iso_ms(reset_ms)), Some(window))
            }
            None => (None, None),
        };
        metrics.push(UsageMetric {
            label: bucket.to_string(),
            value: used,
            unit: MetricUnit::Percent,
            resets_at,
            starts_at: None,
            window_seconds,
        });
    }
    metrics
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn as_json(metric: &UsageMetric) -> Value {
        serde_json::to_value(metric).expect("serialize")
    }

    #[test]
    fn maps_claude_oauth_usage_windows_skipping_null_sub_windows() {
        let metrics = parse_claude_usage(&json!({
            "five_hour": { "utilization": 38, "resets_at": "2026-06-01T12:20:00Z" },
            "seven_day": { "utilization": 23, "resets_at": "2026-06-05T09:59:59Z" },
            "seven_day_opus": null,
            "seven_day_sonnet": { "utilization": 12, "resets_at": "2026-06-05T09:59:59Z" },
        }));
        assert_eq!(metrics[0].label, "5h window");
        assert_eq!(metrics[0].value, 38.0);
        assert_eq!(metrics.len(), 3);
        assert_eq!(
            as_json(&metrics[0]),
            json!({"label":"5h window","value":38,"unit":"percent","resetsAt":"2026-06-01T12:20:00Z","windowSeconds":18000})
        );
    }

    #[test]
    fn derives_claude_plan_from_the_profile_payload() {
        assert_eq!(parse_claude_plan(&json!({"account": {"has_claude_max": true}})).as_deref(), Some("Max"));
        assert_eq!(parse_claude_plan(&json!({"account": {"has_claude_pro": true}})).as_deref(), Some("Pro"));
        assert_eq!(parse_claude_plan(&json!({})), None);
    }

    #[test]
    fn maps_codex_usage_windows_with_labels_and_epoch_resets() {
        let usage = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": { "used_percent": 1, "limit_window_seconds": 18000, "reset_at": 1_780_325_732 },
                "secondary_window": { "used_percent": 0, "limit_window_seconds": 604800, "reset_at": 1_780_912_532 },
            },
        });
        let metrics = parse_codex_usage(&usage, 0.0);
        assert_eq!(metrics[0].label, "5h window");
        assert_eq!(metrics[1].label, "1wk window");
        assert_eq!(parse_codex_plan(&usage).as_deref(), Some("Plus"));
        assert_eq!(metrics[0].resets_at.as_deref(), Some("2026-06-01T14:55:32.000Z"));
    }

    #[test]
    fn maps_cursor_current_period_usage_to_model_bars() {
        let (start, end) = (1_779_863_074_000_i64, 1_782_541_474_000_i64);
        let metrics = parse_cursor_usage(&json!({
            "billingCycleStart": start.to_string(),
            "billingCycleEnd": end.to_string(),
            "planUsage": { "autoPercentUsed": 55.27, "apiPercentUsed": 100 },
        }));
        assert_eq!(metrics[0].label, "Cursor Models");
        assert_eq!(metrics[1].label, "Other Models");
        assert_eq!(metrics[0].starts_at.as_deref(), Some(iso_ms(start).as_str()));
        assert_eq!(parse_cursor_plan(&json!({"planInfo": {"planName": "Pro"}})).as_deref(), Some("Pro"));
    }

    #[test]
    fn summarizes_grok_bot_events_without_inventing_a_quota_percentage() {
        let summary = summarize_grok_bot_usage_events(&[
            json!({"tokenUsage": {"totalCents": 20.5}, "chargedCents": 0}),
            json!({"tokenUsage": {"totalCents": 9.5}, "chargedCents": 4.75}),
        ]);
        assert_eq!(
            summary,
            GrokBotUsageSummary { event_count: 2.0, model_cost_cents: 30.0, included_plan_cents: 4.75 }
        );
        let metrics = parse_grok_bot_metrics(&summary, None, None);
        let value = |label: &str| metrics.iter().find(|m| m.label == label).map(|m| m.value);
        assert_eq!(value("Events"), Some(2.0));
        assert_eq!(value("Included-plan usage"), Some(0.0475));
    }

    #[test]
    fn maps_grok_bot_sand_usage_status_to_a_weekly_percent_window() {
        let metric = parse_grok_bot_weekly_usage(&json!({
            "currentPeriodStart": "2026-09-24T09:35:34.682Z",
            "nextResetTimestampUtc": "2026-10-01T09:35:34.682Z",
            "usagePercent": 5.319531,
            "hasAvailableUsage": true,
            "hasNonZeroIncludedLimit": true,
        }));
        assert_eq!(
            metric.map(|m| as_json(&m)),
            Some(json!({
                "label": "Weekly", "value": 5.319531, "unit": "percent",
                "startsAt": "2026-09-24T09:35:34.682Z", "resetsAt": "2026-10-01T09:35:34.682Z",
                "windowSeconds": 7 * 24 * 3600,
            }))
        );
    }

    #[test]
    fn reads_omitted_proto3_grok_bot_fields_as_zero_percent_or_exhausted() {
        let base = json!({"nextResetTimestampUtc": "2026-10-01T09:35:34.682Z", "hasNonZeroIncludedLimit": true});
        let with = |extra: Value| {
            let mut merged = base.clone();
            if let (Some(m), Some(e)) = (merged.as_object_mut(), extra.as_object()) {
                m.extend(e.clone());
            }
            merged
        };
        assert_eq!(parse_grok_bot_weekly_usage(&with(json!({"hasAvailableUsage": true}))).map(|m| m.value), Some(0.0));
        assert_eq!(parse_grok_bot_weekly_usage(&with(json!({"usagePercent": 97}))).map(|m| m.value), Some(100.0));
        assert_eq!(parse_grok_bot_weekly_usage(&with(json!({"hasNonZeroIncludedLimit": null}))), None);
        assert_eq!(parse_grok_bot_weekly_usage(&json!({"hasNonZeroIncludedLimit": true, "usagePercent": 5})), None);
    }

    #[test]
    fn parses_openrouter_key_into_usd_metrics() {
        let metrics = parse_openrouter_key(&json!({
            "limit": 0, "limit_remaining": 0, "is_free_tier": false, "usage": 12.5,
            "usage_daily": 0.05, "usage_weekly": 1.2, "usage_monthly": 5.0, "byok_usage": 0,
        }));
        assert_eq!(metrics.len(), 4);
        assert_eq!(
            (metrics[0].label.as_str(), metrics[0].value, metrics[0].unit),
            ("Daily usage", 0.05, MetricUnit::Usd)
        );
        assert_eq!(metrics[1].label, "Weekly usage");
        assert_eq!(metrics[2].label, "Monthly usage");
        assert_eq!((metrics[3].label.as_str(), metrics[3].value), ("Total usage", 12.5));
    }

    #[test]
    fn includes_budget_remaining_when_a_spending_cap_is_set() {
        let metrics = parse_openrouter_key(&json!({
            "limit": 10, "limit_remaining": 3.5, "is_free_tier": false, "usage": 6.5,
            "usage_daily": 0.1, "usage_weekly": 2.0, "usage_monthly": 6.5,
        }));
        assert_eq!(metrics.len(), 5);
        let budget = metrics.iter().find(|m| m.label == "Monthly budget remaining");
        assert_eq!(budget.map(|m| m.value), Some(3.5));
    }

    #[test]
    fn shows_free_tier_credits_when_is_free_tier_is_true() {
        let metrics = parse_openrouter_key(&json!({
            "limit": 10, "limit_remaining": 7.5, "is_free_tier": true, "usage": 2.5,
            "usage_daily": 0.1, "usage_weekly": 1.0, "usage_monthly": 2.5,
        }));
        let credits = metrics.iter().find(|m| m.label == "Free-tier credits remaining");
        assert_eq!(credits.map(|m| m.value), Some(7.5));
    }

    #[test]
    fn handles_an_empty_all_zero_openrouter_key_response() {
        let metrics = parse_openrouter_key(&json!({
            "limit": 0, "limit_remaining": 0, "is_free_tier": false, "usage": 0,
            "usage_daily": 0, "usage_weekly": 0, "usage_monthly": 0,
        }));
        assert_eq!(metrics.len(), 3);
        assert_eq!((metrics[0].label.as_str(), metrics[0].value), ("Daily usage", 0.0));
    }

    #[test]
    fn credential_files_parse_and_expire() {
        let claude = parse_claude_credentials(
            r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":1000,"subscriptionType":"max"}}"#,
        );
        let claude = claude.expect("claude");
        assert!(is_expired(&claude, 1000.0));
        assert!(!is_expired(&claude, 999.0));
        assert_eq!(parse_claude_credentials(r#"{"claudeAiOauth":{}}"#), None);
        assert_eq!(parse_cursor_auth_file(r#"{"accessToken":"abc"}"#).as_deref(), Some("abc"));
        // header.payload.sig with payload {"exp": 2000}
        let jwt = format!("h.{}.s", URL_SAFE_NO_PAD.encode(br#"{"exp":2000}"#));
        let codex = parse_codex_auth_file(&format!(r#"{{"tokens":{{"access_token":"{jwt}","account_id":"acct"}}}}"#));
        assert_eq!(codex.and_then(|c| c.expires_at), Some(2_000_000.0));
    }

    #[test]
    fn antigravity_auth_plan_and_buckets_parse() {
        let auth = parse_antigravity_auth_file(
            r#"{"token":{"access_token":"ya29.test","expiry":"2026-11-23T05:14:13.742419335Z"},"auth_method":"consumer"}"#,
        )
        .expect("antigravity auth");
        assert_eq!(auth.access_token, "ya29.test");
        let exp = auth.expires_at.expect("expiry");
        assert!(is_antigravity_expired(&auth, exp));
        assert!(!is_antigravity_expired(&auth, exp - 1.0));
        assert_eq!(parse_antigravity_auth_file("{}"), None);

        assert_eq!(
            parse_antigravity_plan(&json!({"paidTier": {"name": "Google AI Pro"}, "currentTier": {"id": "free-tier"}}))
                .as_deref(),
            Some("Google AI Pro")
        );
        assert_eq!(
            parse_antigravity_plan(&json!({"currentTier": {"id": "free-tier", "name": "Antigravity"}})).as_deref(),
            Some("Free")
        );

        let now = parse_ms("2026-11-23T04:00:00Z").expect("now") as f64;
        let metrics = parse_antigravity_usage(
            &json!({
                "models": {
                    "chat_20706": {"isInternal": true, "quotaInfo": {"remainingFraction": 0.1}},
                    "tab_flash_lite_preview": {"quotaInfo": {"remainingFraction": 0.2}},
                    "gemini-2.5-pro": {"displayName": "Gemini 2.5 Pro", "quotaInfo": {"remainingFraction": 0.75, "resetTime": "2026-11-23T09:00:00Z"}},
                    "gemini-3-pro-high": {"displayName": "Gemini 3 Pro (High)", "quotaInfo": {"remainingFraction": 0.6, "resetTime": "2026-11-23T08:30:00Z"}},
                    "gemini-3-flash": {"displayName": "Gemini 3 Flash", "quotaInfo": {"remainingFraction": 1.0, "resetTime": "2026-11-23T09:00:00Z"}},
                    "claude-opus-5-5-high": {"displayName": "Claude Opus 5.5 (High)", "quotaInfo": {"remainingFraction": 0.425, "resetTime": "2026-11-26T04:00:00Z"}},
                }
            }),
            now,
        );
        assert_eq!(metrics.len(), 3);
        assert_eq!(
            (metrics[0].label.as_str(), metrics[0].value, metrics[0].window_seconds),
            ("Gemini Pro", 40.0, Some(18_000.0))
        );
        assert_eq!(metrics[0].resets_at.as_deref(), Some("2026-11-23T08:30:00.000Z"));
        assert_eq!((metrics[1].label.as_str(), metrics[1].value), ("Gemini Flash", 0.0));
        assert_eq!(
            (metrics[2].label.as_str(), metrics[2].value, metrics[2].window_seconds),
            ("Claude / GPT", 57.5, Some(604_800.0))
        );
    }
}
