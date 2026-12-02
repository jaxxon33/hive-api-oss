//! Calling the provider APIs, with buzz-ui's caching: a 5-minute cache
//! (45 s when any provider errored), shared in-flight polls, and the last
//! good reading shown when a refresh fails.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::local::*;
use super::types::*;
use crate::agents::read_openrouter_key;
use crate::config::Config;
use crate::jstime::{iso_ms, now_ms};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const LEDGER_TIMEOUT: Duration = Duration::from_secs(240);
const CACHE_MS: i64 = 300_000;
const ERROR_CACHE_MS: i64 = 45_000;
const GROK_PAGE_SIZE: u32 = 1_000;
const MAX_GROK_PAGES: u32 = 100;

type Headers = Vec<(&'static str, String)>;

struct Cached {
    expires: i64,
    polled_at: i64,
    payload: UsagePayload,
}

#[derive(Clone)]
struct GrokLedgerState {
    cycle_start: String,
    event_count: f64,
    model_cost_cents: f64,
    included_plan_cents: f64,
    seen: HashSet<String>,
}

struct GrokMetrics {
    completed_at: i64,
    cycle_start: String,
    metrics: Vec<UsageMetric>,
}

/// Provider quota poller with caching.
#[derive(Clone)]
pub struct UsageService {
    client: reqwest::Client,
    cache: Arc<Mutex<Option<Cached>>>,
    gate: Arc<tokio::sync::Mutex<()>>,
    last_good: Arc<Mutex<HashMap<String, UsageProvider>>>,
    grok: Arc<tokio::sync::Mutex<Option<GrokLedgerState>>>,
    grok_refresh: Arc<tokio::sync::Mutex<()>>,
    grok_metrics: Arc<Mutex<Option<GrokMetrics>>>,
    dashboard_base: String,
    ledger_timeout: Duration,
}

impl Default for UsageService {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageService {
    /// A poller with an empty cache.
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().unwrap_or_default(),
            cache: Arc::new(Mutex::new(None)),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            last_good: Arc::new(Mutex::new(HashMap::new())),
            grok: Arc::new(tokio::sync::Mutex::new(None)),
            grok_refresh: Arc::new(tokio::sync::Mutex::new(())),
            grok_metrics: Arc::new(Mutex::new(None)),
            dashboard_base: "https://api2.cursor.sh/aiserver.v1.DashboardService".into(),
            ledger_timeout: LEDGER_TIMEOUT,
        }
    }

    fn cached(&self, now: i64) -> Option<UsagePayload> {
        let cache = self.cache.lock().ok()?;
        cache.as_ref().filter(|c| now < c.expires).map(|c| c.payload.clone())
    }

    /// `fresh` skips the 5-minute cache (manual Refresh); a poll already in
    /// flight is shared.
    pub async fn get(&self, config: &Config, fresh: bool) -> UsagePayload {
        let requested = now_ms();
        if !fresh {
            if let Some(payload) = self.cached(requested) {
                return payload;
            }
        }
        let _gate = self.gate.lock().await;
        // Someone else polled while we waited: share their result.
        if let Ok(cache) = self.cache.lock() {
            if let Some(c) = cache.as_ref().filter(|c| c.polled_at >= requested) {
                return c.payload.clone();
            }
        }
        if !fresh {
            if let Some(payload) = self.cached(now_ms()) {
                return payload;
            }
        }
        let payload = self.poll(config).await;
        let degraded = payload.providers.iter().any(|p| p.status == UsageProviderStatus::Error);
        if let Ok(mut cache) = self.cache.lock() {
            let now = now_ms();
            *cache = Some(Cached {
                expires: now + if degraded { ERROR_CACHE_MS } else { CACHE_MS },
                polled_at: now,
                payload: payload.clone(),
            });
        }
        payload
    }

    /// Poll every provider once.
    pub async fn poll(&self, config: &Config) -> UsagePayload {
        if let Some(url) = config.usage_source_url.as_deref() {
            return self.poll_source(url, config.usage_source_token.as_deref()).await;
        }
        let (claude, codex, cursor, antigravity, openrouter) = tokio::join!(
            self.poll_claude(config),
            self.poll_codex(config),
            self.poll_cursor(config),
            self.poll_antigravity(config),
            self.poll_openrouter(config),
        );
        let providers = std::iter::once(claude)
            .chain(std::iter::once(codex))
            .chain(std::iter::once(openrouter))
            .chain(cursor)
            .chain(std::iter::once(antigravity))
            .map(|p| self.with_stale_fallback(p))
            .collect();
        UsagePayload { refreshed_at: iso_ms(now_ms()), cache_seconds: 300, providers }
    }

    /// Read the configured Quota Monitor helper instead of the providers.
    async fn poll_source(&self, url: &str, token: Option<&str>) -> UsagePayload {
        let headers: Headers = token.map(|t| vec![("authorization", format!("Bearer {t}"))]).unwrap_or_default();
        let providers = match self.get_json(url, &headers).await {
            Ok(body) => super::source::providers_from_source(&body)
                .ok_or_else(|| "the usage source returned no providers".to_string()),
            Err(error) => Err(error),
        };
        let providers = match providers {
            Ok(providers) => providers.into_iter().map(|p| self.with_stale_fallback(p)).collect(),
            Err(error) => {
                let last_good: Vec<UsageProvider> =
                    self.last_good.lock().map(|last| last.values().cloned().collect()).unwrap_or_default();
                if last_good.is_empty() {
                    vec![error_provider("usage-source", "Usage source", "Quota Monitor helper", &error)]
                } else {
                    let mut stale: Vec<UsageProvider> = last_good
                        .into_iter()
                        .map(|p| self.with_stale_fallback(note_error(&p.id, &p.label, &p.scope, &error)))
                        .collect();
                    stale.sort_by(|a, b| a.id.cmp(&b.id));
                    stale
                }
            }
        };
        UsagePayload { refreshed_at: iso_ms(now_ms()), cache_seconds: 300, providers }
    }

    fn with_stale_fallback(&self, provider: UsageProvider) -> UsageProvider {
        let Ok(mut last_good) = self.last_good.lock() else {
            return provider;
        };
        match provider.status {
            UsageProviderStatus::Ok => {
                last_good.insert(provider.id.clone(), provider.clone());
                provider
            }
            UsageProviderStatus::Error => match last_good.get(&provider.id) {
                Some(previous) => UsageProvider {
                    note: format!(
                        "{} (Showing the last successful reading; the latest refresh failed.)",
                        previous.note
                    ),
                    ..previous.clone()
                },
                None => provider,
            },
            UsageProviderStatus::NotConfigured => provider,
        }
    }

    async fn fetch_json(
        &self,
        method: Method,
        url: &str,
        headers: &Headers,
        body: Option<String>,
    ) -> Result<Value, String> {
        let mut request = self.client.request(method, url).header("cache-control", "no-store");
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|e| e.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("request failed ({})", response.status().as_u16()));
        }
        response.json::<Value>().await.map_err(|e| e.without_url().to_string())
    }

    async fn get_json(&self, url: &str, headers: &Headers) -> Result<Value, String> {
        self.fetch_json(Method::GET, url, headers, None).await
    }

    async fn poll_antigravity(&self, config: &Config) -> UsageProvider {
        let (id, label, scope) = ("antigravity", "Antigravity", "Subscription quota");
        let Some(auth) = read_antigravity_auth(&config.home, config.antigravity_auth_path.as_deref()) else {
            return not_configured(
                id,
                label,
                scope,
                "No Antigravity OAuth session found on this host. Run `agy` and sign in.",
            );
        };
        if is_antigravity_expired(&auth, now_ms() as f64) {
            return note_error(id, label, scope, "Antigravity OAuth token has expired. Run `agy` to refresh it.");
        }
        let headers: Headers = vec![
            ("authorization", format!("Bearer {}", auth.access_token)),
            ("content-type", "application/json".into()),
            ("user-agent", "antigravity".into()),
        ];
        let project = read_antigravity_project(&config.home);
        let models_body = match project {
            Some(p) => json!({ "project": p }).to_string(),
            None => "{}".to_string(),
        };
        let tier_body = json!({ "metadata": { "ideType": "ANTIGRAVITY" } }).to_string();
        let (models, tier) = tokio::join!(
            self.fetch_json(
                Method::POST,
                "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
                &headers,
                Some(models_body),
            ),
            self.fetch_json(
                Method::POST,
                "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
                &headers,
                Some(tier_body),
            ),
        );
        match models {
            Ok(models) => {
                let plan = tier.ok().and_then(|t| parse_antigravity_plan(&t));
                ok_provider(
                    id,
                    label,
                    &plan.map_or_else(|| scope.to_string(), |p| format!("{p} subscription")),
                    "Account-wide Antigravity model pool quotas (read-only).",
                    parse_antigravity_usage(&models, now_ms() as f64),
                )
            }
            Err(error) => error_provider(id, label, scope, &error),
        }
    }

    async fn poll_openrouter(&self, config: &Config) -> UsageProvider {
        let Some(key) = read_openrouter_key(config).await else {
            return not_configured(
                "openrouter",
                "OpenRouter",
                "Account usage",
                "No OpenRouter API key found in agent env files.",
            );
        };
        let headers = vec![("authorization", format!("Bearer {key}"))];
        match self.get_json("https://openrouter.ai/api/v1/key", &headers).await {
            Ok(response) => {
                let inner = response.get("data").cloned().unwrap_or(Value::Null);
                ok_provider(
                    "openrouter",
                    "OpenRouter",
                    "Account usage",
                    "OpenRouter account-level usage. Shared across all agents using this key.",
                    parse_openrouter_key(&inner),
                )
            }
            Err(error) => error_provider("openrouter", "OpenRouter", "Account usage", &error),
        }
    }

    async fn poll_claude(&self, config: &Config) -> UsageProvider {
        let (id, label, scope) = ("claude-code", "Claude", "Shared provider quota");
        let Some(oauth) = read_claude_oauth(&config.home) else {
            return not_configured(
                id,
                label,
                scope,
                "No Claude Code OAuth session found on this host. Run `claude` and sign in.",
            );
        };
        if is_expired(&oauth, now_ms() as f64) {
            return note_error(id, label, scope, "Claude Code OAuth token has expired. Run `claude` to refresh it.");
        }
        let headers: Headers = vec![
            ("authorization", format!("Bearer {}", oauth.access_token)),
            ("anthropic-beta", "oauth-2025-04-20".into()),
            ("anthropic-version", "2023-06-01".into()),
            ("user-agent", "claude-cli/2.0 (buzz-ui)".into()),
        ];
        let (usage, profile) = tokio::join!(
            self.get_json("https://api.anthropic.com/api/oauth/usage", &headers),
            self.get_json("https://api.anthropic.com/api/oauth/profile", &headers),
        );
        match usage {
            Ok(usage) => {
                let plan = profile
                    .ok()
                    .and_then(|p| parse_claude_plan(&p))
                    .or_else(|| capitalize(oauth.subscription_type.as_deref()));
                ok_provider(
                    id,
                    label,
                    &plan.map_or_else(|| scope.to_string(), |p| format!("{p} shared provider quota")),
                    "Claude and Codex expose account-wide windows, not per-model tanks.",
                    parse_claude_usage(&usage),
                )
            }
            Err(error) => error_provider(id, label, scope, &error),
        }
    }

    async fn poll_codex(&self, config: &Config) -> UsageProvider {
        let (id, label, scope) = ("codex", "Codex", "Shared provider quota");
        let Some(auth) = read_codex_auth(&config.home) else {
            return not_configured(
                id,
                label,
                scope,
                "No Codex session found on this host. Run `codex` and sign in with ChatGPT.",
            );
        };
        if auth.expires_at.is_some_and(|at| now_ms() as f64 >= at) {
            return note_error(id, label, scope, "Codex token has expired. Run `codex` to refresh the session.");
        }
        let mut headers: Headers = vec![("authorization", format!("Bearer {}", auth.access_token))];
        if let Some(account) = &auth.account_id {
            headers.push(("chatgpt-account-id", account.clone()));
        }
        match self.get_json("https://chatgpt.com/backend-api/wham/usage", &headers).await {
            Ok(usage) => {
                let plan = parse_codex_plan(&usage);
                ok_provider(
                    id,
                    label,
                    &plan.map_or_else(|| scope.to_string(), |p| format!("{p} shared provider quota")),
                    "Live 5h/weekly rate-limit windows. Shared across every Codex agent.",
                    parse_codex_usage(&usage, now_ms() as f64),
                )
            }
            Err(error) => error_provider(id, label, scope, &error),
        }
    }

    fn cursor_headers(token: &str) -> Headers {
        vec![
            ("authorization", format!("Bearer {token}")),
            ("content-type", "application/json".into()),
            ("connect-protocol-version", "1".into()),
        ]
    }

    async fn dashboard(&self, headers: &Headers, method: &str) -> Result<Value, String> {
        let url = format!("{}/{method}", self.dashboard_base);
        self.fetch_json(Method::POST, &url, headers, Some("{}".into())).await
    }

    async fn poll_cursor(&self, config: &Config) -> Vec<UsageProvider> {
        let Some(token) = read_cursor_token(&config.home) else {
            return vec![not_configured(
                "cursor",
                "Cursor",
                "Model buckets",
                "No Cursor session found on this host. Run cursor-agent login to sign in.",
            )];
        };
        let headers = Self::cursor_headers(&token);
        let (period, plan_info, me) = tokio::join!(
            self.dashboard(&headers, "GetCurrentPeriodUsage"),
            self.dashboard(&headers, "GetPlanInfo"),
            self.dashboard(&headers, "GetMe"),
        );
        let period = match period {
            Ok(period) => period,
            Err(error) => {
                return vec![
                    error_provider("cursor", "Cursor", "Model buckets", &error),
                    error_provider("cursor-grok-bot", "Grok Bot", "Spending ledger", &error),
                ]
            }
        };
        let plan = plan_info.ok().and_then(|info| parse_cursor_plan(&info));
        let cursor = ok_provider(
            "cursor",
            "Cursor",
            &plan.map_or_else(|| "Model buckets".to_string(), |p| format!("{p} model buckets")),
            "Cursor Models vs Other Models are separate buckets, unlike Claude/Codex.",
            parse_cursor_usage(&period),
        );
        let me = me.ok();
        let (weekly, ledger) = tokio::join!(
            async { self.dashboard(&headers, "GetSandUsageStatus").await.map(|s| parse_grok_bot_weekly_usage(&s)) },
            async { self.grok_ledger_metrics(&headers, &period, me.as_ref()) },
        );
        let weekly_metric = weekly.as_ref().ok().cloned().flatten();
        let ledger_metrics = ledger.as_ref().ok().cloned().unwrap_or_default();
        let ledger_note = self
            .grok_metrics
            .lock()
            .ok()
            .and_then(|cached| {
                cached
                    .as_ref()
                    .filter(|c| period.get("billingCycleStart").and_then(Value::as_str) == Some(c.cycle_start.as_str()))
                    .map(|c| format!("Spending ledger last completed at {}.", iso_ms(c.completed_at)))
            })
            .unwrap_or_else(|| "Spending ledger is updating separately; complete totals are not available yet.".into());
        let grok_bot = match (&weekly_metric, &ledger) {
            (None, Err(ledger_error)) => {
                let reason = match &weekly {
                    Err(weekly_error) => weekly_error,
                    Ok(_) => ledger_error,
                };
                error_provider("cursor-grok-bot", "Grok Bot", "Weekly included usage", reason)
            }
            _ => {
                let metrics = match weekly_metric {
                    Some(weekly) => std::iter::once(weekly).chain(ledger_metrics.clone()).collect(),
                    None => ledger_metrics,
                };
                let has_weekly = metrics.iter().any(|m| m.label == GROK_BOT_WEEKLY_LABEL);
                ok_provider(
                    "cursor-grok-bot",
                    "Grok Bot",
                    if has_weekly { "Weekly included usage" } else { "Spending ledger" },
                    &format!(
                        "{} {}",
                        if has_weekly {
                            "Grok Bot's weekly included usage is a separate pool from Cursor's monthly model buckets."
                        } else {
                            "Cursor did not return Grok Bot's weekly meter; showing the cycle spending ledger only."
                        },
                        ledger_note
                    ),
                    metrics,
                )
            }
        };
        vec![cursor, grok_bot]
    }

    fn grok_ledger_metrics(
        &self,
        headers: &Headers,
        period: &Value,
        me: Option<&Value>,
    ) -> Result<Vec<UsageMetric>, String> {
        let user_id = me.and_then(|m| read_number(m.get("userId")));
        let text = |key: &str| period.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(user_id), Some(cycle_start), Some(cycle_end)) =
            (user_id, text("billingCycleStart"), text("billingCycleEnd"))
        else {
            return Err("Cursor did not return Grok Bot billing identifiers".into());
        };
        // Only one auxiliary ledger walk is active. It may take many pages;
        // it must not delay the weekly meter or any other provider's response.
        if let Ok(guard) = self.grok_refresh.clone().try_lock_owned() {
            let service = self.clone();
            let headers = headers.clone();
            let cycle_start = cycle_start.to_string();
            let cycle_end = cycle_end.to_string();
            tokio::spawn(async move {
                let _guard = guard;
                match tokio::time::timeout(
                    service.ledger_timeout,
                    service.collect_grok_ledger_metrics(&headers, user_id, &cycle_start, &cycle_end),
                )
                .await
                {
                    Ok(Ok(metrics)) => {
                        if let Ok(mut cached) = service.grok_metrics.lock() {
                            *cached = Some(GrokMetrics { completed_at: now_ms(), cycle_start, metrics });
                        }
                    }
                    // Never publish partial monetary totals or expose request credentials.
                    _ => tracing::warn!("Grok spending ledger refresh failed or timed out"),
                }
            });
        }
        self.grok_metrics
            .lock()
            .ok()
            .and_then(|cached| cached.as_ref().filter(|c| c.cycle_start == cycle_start).map(|c| c.metrics.clone()))
            .ok_or_else(|| "Grok spending ledger is updating separately".into())
    }

    async fn collect_grok_ledger_metrics(
        &self,
        headers: &Headers,
        user_id: f64,
        cycle_start: &str,
        cycle_end: &str,
    ) -> Result<Vec<UsageMetric>, String> {
        let summary = self.poll_grok_ledger(headers, user_id, cycle_start, cycle_end).await?;
        let iso = |value: &str| value.parse::<f64>().ok().filter(|ms| *ms > 0.0).map(|ms| iso_ms(ms as i64));
        Ok(parse_grok_bot_metrics(&summary, iso(cycle_start), iso(cycle_end)))
    }

    async fn poll_grok_ledger(
        &self,
        headers: &Headers,
        user_id: f64,
        cycle_start: &str,
        cycle_end: &str,
    ) -> Result<GrokBotUsageSummary, String> {
        let mut guard = self.grok.lock().await;
        for attempt in 0..2 {
            let mut state = match guard.as_ref().filter(|s| attempt == 0 && s.cycle_start == cycle_start).cloned() {
                Some(previous) => previous,
                None => GrokLedgerState {
                    cycle_start: cycle_start.to_string(),
                    event_count: 0.0,
                    model_cost_cents: 0.0,
                    included_plan_cents: 0.0,
                    seen: HashSet::new(),
                },
            };
            let mut reported_total: Option<usize> = None;
            for page in 1..=MAX_GROK_PAGES {
                let body = json!({
                    "teamId": 0, "userId": user_id, "startDate": cycle_start, "endDate": cycle_end,
                    "page": page, "pageSize": GROK_PAGE_SIZE, "clientType": "grok-bot",
                });
                let response = self
                    .fetch_json(
                        Method::POST,
                        &format!("{}/GetFilteredUsageEvents", self.dashboard_base),
                        headers,
                        Some(body.to_string()),
                    )
                    .await?;
                let total = read_number(response.get("totalUsageEventsCount"))
                    .ok_or_else(|| "Cursor did not return the Grok Bot event count".to_string())?;
                let total = total as usize;
                reported_total = Some(total);
                let events: Vec<Value> =
                    response.get("usageEventsDisplay").and_then(Value::as_array).cloned().unwrap_or_default();
                let mut unseen = Vec::new();
                for event in &events {
                    let signature = hex::encode(Sha256::digest(event.to_string().as_bytes()));
                    if state.seen.insert(signature) {
                        unseen.push(event.clone());
                    }
                }
                let added = summarize_grok_bot_usage_events(&unseen);
                state.model_cost_cents += added.model_cost_cents;
                state.included_plan_cents += added.included_plan_cents;
                if state.seen.len() >= total {
                    break;
                }
                if events.is_empty() {
                    return Err("Cursor returned an incomplete Grok Bot ledger".into());
                }
                if page == MAX_GROK_PAGES {
                    return Err("Grok Bot ledger exceeded the polling safety limit".into());
                }
            }
            let total = reported_total.ok_or_else(|| "Cursor returned no Grok Bot ledger pages".to_string())?;
            if total < state.seen.len() {
                // The ledger shrank: start over from scratch.
                continue;
            }
            if state.seen.len() < total {
                return Err("Cursor returned an incomplete Grok Bot ledger".into());
            }
            state.event_count = total as f64;
            let summary = GrokBotUsageSummary {
                event_count: state.event_count,
                model_cost_cents: state.model_cost_cents,
                included_plan_cents: state.included_plan_cents,
            };
            *guard = Some(state);
            return Ok(summary);
        }
        Err("Cursor returned an inconsistent Grok Bot ledger".into())
    }
}

fn ok_provider(id: &str, label: &str, scope: &str, note: &str, metrics: Vec<UsageMetric>) -> UsageProvider {
    UsageProvider {
        id: id.into(),
        label: label.into(),
        status: UsageProviderStatus::Ok,
        scope: scope.into(),
        note: note.into(),
        metrics,
    }
}

fn not_configured(id: &str, label: &str, scope: &str, note: &str) -> UsageProvider {
    UsageProvider {
        id: id.into(),
        label: label.into(),
        status: UsageProviderStatus::NotConfigured,
        scope: scope.into(),
        note: note.into(),
        metrics: Vec::new(),
    }
}

/// An error provider whose note comes from a request failure.
pub fn error_provider(id: &str, label: &str, scope: &str, message: &str) -> UsageProvider {
    let note = if message.contains("(429)") {
        "Provider rate-limited the usage endpoint. The dashboard will retry on the next refresh.".to_string()
    } else {
        format!("Provider request failed: {message}.")
    };
    note_error(id, label, scope, &note)
}

fn note_error(id: &str, label: &str, scope: &str, note: &str) -> UsageProvider {
    UsageProvider {
        id: id.into(),
        label: label.into(),
        status: UsageProviderStatus::Error,
        scope: scope.into(),
        note: note.into(),
        metrics: Vec::new(),
    }
}

fn capitalize(value: Option<&str>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    let mut chars = value.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().collect::<String>() + chars.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_ledger_does_not_hold_quotas_and_only_complete_totals_are_cached() {
        use axum::{routing::post, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/GetCurrentPeriodUsage",
                post(|| async {
                    Json(json!({
                        "billingCycleStart":"1780000000000", "billingCycleEnd":"1790000000000",
                        "planUsage":{"autoPercentUsed":25}
                    }))
                }),
            )
            .route("/GetPlanInfo", post(|| async { Json(json!({})) }))
            .route("/GetMe", post(|| async { Json(json!({"userId":1})) }))
            .route(
                "/GetSandUsageStatus",
                post(|| async {
                    Json(json!({
                        "hasNonZeroIncludedLimit":true, "hasAvailableUsage":true, "usagePercent":32,
                        "currentPeriodStart":"2026-10-01T00:00:00Z", "nextResetTimestampUtc":"2026-10-08T00:00:00Z"
                    }))
                }),
            )
            .route(
                "/GetFilteredUsageEvents",
                post({
                    let started = started.clone();
                    let release = release.clone();
                    let calls = calls.clone();
                    move || {
                        let started = started.clone();
                        let release = release.clone();
                        let calls = calls.clone();
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            started.notify_one();
                            release.notified().await;
                            Json(json!({"totalUsageEventsCount":0,"usageEventsDisplay":[]}))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut service = UsageService::new();
        service.dashboard_base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".config/cursor")).unwrap();
        std::fs::write(dir.path().join(".config/cursor/auth.json"), r#"{"accessToken":"fixture"}"#).unwrap();
        let mut config = Config::for_tests(dir.path().join("state"));
        config.home = dir.path().to_path_buf();
        config.agents_dir = dir.path().join("agents");
        let payload = tokio::time::timeout(Duration::from_secs(1), service.poll(&config))
            .await
            .expect("healthy providers must return while the ledger is blocked");
        let grok = payload.providers.iter().find(|p| p.id == "cursor-grok-bot").unwrap();
        assert_eq!(grok.status, UsageProviderStatus::Ok);
        assert_eq!(grok.metrics.len(), 1);
        assert_eq!(grok.metrics[0].value, 32.0);
        started.notified().await;
        service.poll_cursor(&config).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "concurrent polls must share the ledger job");
        assert!(service.grok_metrics.lock().unwrap().is_none(), "no partial monetary totals");
        release.notify_one();
        let _finished = tokio::time::timeout(Duration::from_secs(1), service.grok_refresh.lock()).await.unwrap();
        let cached = service.grok_metrics.lock().unwrap();
        assert_eq!(cached.as_ref().unwrap().cycle_start, "1780000000000");
        assert!(!cached.as_ref().unwrap().metrics.is_empty());
        drop(cached);
        // A new billing cycle must never show the previous cycle's money.
        assert!(service
            .grok_ledger_metrics(
                &vec![],
                &json!({
                    "billingCycleStart":"1800000000000", "billingCycleEnd":"1810000000000"
                }),
                Some(&json!({"userId":1}))
            )
            .is_err());
        server.abort();
    }

    #[tokio::test]
    async fn timed_out_ledger_keeps_the_previous_complete_state_and_releases_the_job() {
        use axum::{routing::post, Json, Router};
        let app = Router::new().route(
            "/GetFilteredUsageEvents",
            post(|| async {
                std::future::pending::<()>().await;
                Json(json!({}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut service = UsageService::new();
        service.dashboard_base = format!("http://{}", listener.local_addr().unwrap());
        service.ledger_timeout = Duration::from_millis(25);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cycle = "1780000000000";
        *service.grok.lock().await = Some(GrokLedgerState {
            cycle_start: cycle.into(),
            event_count: 1.0,
            model_cost_cents: 125.0,
            included_plan_cents: 100.0,
            seen: HashSet::from(["previous".into()]),
        });
        let metrics = vec![UsageMetric::plain("Model-cost equivalent", 1.25, MetricUnit::Usd)];
        *service.grok_metrics.lock().unwrap() =
            Some(GrokMetrics { completed_at: now_ms(), cycle_start: cycle.into(), metrics: metrics.clone() });
        let period = json!({"billingCycleStart":cycle,"billingCycleEnd":"1790000000000"});
        assert_eq!(service.grok_ledger_metrics(&vec![], &period, Some(&json!({"userId":1}))).unwrap(), metrics);
        let _finished = tokio::time::timeout(Duration::from_secs(1), service.grok_refresh.lock()).await.unwrap();
        let previous = service.grok.lock().await;
        assert_eq!(previous.as_ref().unwrap().model_cost_cents, 125.0);
        assert_eq!(previous.as_ref().unwrap().seen.len(), 1);
        assert_eq!(service.grok_metrics.lock().unwrap().as_ref().unwrap().metrics, metrics);
        server.abort();
    }

    #[test]
    fn rate_limits_and_failures_get_the_buzz_ui_notes() {
        let limited = error_provider("codex", "Codex", "s", "request failed (429)");
        assert_eq!(limited.status, UsageProviderStatus::Error);
        assert!(limited.note.starts_with("Provider rate-limited"));
        let failed = error_provider("codex", "Codex", "s", "request failed (500)");
        assert_eq!(failed.note, "Provider request failed: request failed (500).");
    }

    #[test]
    fn a_failed_refresh_shows_the_last_good_reading() {
        let service = UsageService::new();
        let good = ok_provider("codex", "Codex", "s", "fine", vec![UsageMetric::plain("x", 1.0, MetricUnit::Count)]);
        assert_eq!(service.with_stale_fallback(good.clone()), good);
        let bad = note_error("codex", "Codex", "s", "boom");
        let shown = service.with_stale_fallback(bad);
        assert_eq!(shown.status, UsageProviderStatus::Ok);
        assert_eq!(shown.note, "fine (Showing the last successful reading; the latest refresh failed.)");
        // A provider with no history stays an error.
        let other = note_error("cursor", "Cursor", "s", "boom");
        assert_eq!(service.with_stale_fallback(other.clone()), other);
    }

    #[test]
    fn capitalize_matches_buzz_ui() {
        assert_eq!(capitalize(Some("max")).as_deref(), Some("Max"));
        assert_eq!(capitalize(Some("")), None);
        assert_eq!(capitalize(None), None);
    }
}
