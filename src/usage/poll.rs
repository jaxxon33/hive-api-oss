//! Poll a quota feed configured by the server administrator. Concurrent
//! requests share the cache, and a failed refresh keeps the last good reading.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::types::*;
use crate::config::Config;
use crate::jstime::{iso_ms, now_ms};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_MS: i64 = 300_000;
const ERROR_CACHE_MS: i64 = 45_000;

struct Cached {
    expires: i64,
    polled_at: i64,
    payload: UsagePayload,
}

/// Fetches and caches readings from the configured quota feed.
#[derive(Clone)]
pub struct UsageService {
    client: reqwest::Client,
    cache: Arc<Mutex<Option<Cached>>>,
    gate: Arc<tokio::sync::Mutex<()>>,
    last_good: Arc<Mutex<HashMap<String, UsageProvider>>>,
}

impl Default for UsageService {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageService {
    /// Start with an empty cache and no feed request in flight.
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().unwrap_or_default(),
            cache: Arc::new(Mutex::new(None)),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            last_good: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn cached(&self, now: i64) -> Option<UsagePayload> {
        let cache = self.cache.lock().ok()?;
        cache.as_ref().filter(|c| now < c.expires).map(|c| c.payload.clone())
    }

    /// `fresh` skips the 5-minute cache (manual Refresh); a poll already in
    /// flight is shared.
    pub async fn get(&self, config: &Config, fresh: bool) -> UsagePayload {
        let Some(url) = config.usage_source_url.as_deref() else {
            return UsagePayload { refreshed_at: iso_ms(now_ms()), cache_seconds: 300, providers: Vec::new() };
        };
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
        let payload = self.poll_source(url, config.usage_source_token.as_deref()).await;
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

    /// Read a quota feed configured by the server administrator.
    async fn poll_source(&self, url: &str, token: Option<&str>) -> UsagePayload {
        let providers = match self.fetch_feed(url, token).await {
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
                    vec![note_error("usage-source", "Usage feed", "", &error)]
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

    async fn fetch_feed(&self, url: &str, token: Option<&str>) -> Result<Value, String> {
        let mut request = self.client.get(url).header("cache-control", "no-store");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|e| e.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("quota feed request failed ({})", response.status().as_u16()));
        }
        response.json::<Value>().await.map_err(|e| e.without_url().to_string())
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;

    #[tokio::test]
    async fn reads_the_configured_feed_with_its_bearer_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("feed listener");
        let address = listener.local_addr().expect("feed address");
        let app = Router::new().route(
            "/feed",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-feed-token");
                Json(json!({
                    "providers": [{
                        "id": "custom-feed",
                        "label": "Example quota",
                        "status": "ok",
                        "metrics": [{"label": "Monthly", "unit": "percent", "value": 42}]
                    }]
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("serve feed") });
        let dir = tempfile::tempdir().expect("state directory");
        let mut config = Config::for_tests(dir.path().to_path_buf());
        config.usage_source_url = Some(format!("http://{address}/feed"));
        config.usage_source_token = Some("fixture-feed-token".into());
        let payload = UsageService::new().get(&config, false).await;
        server.abort();
        assert_eq!(payload.providers.len(), 1);
        assert_eq!(payload.providers[0].id, "custom-feed");
        assert_eq!(payload.providers[0].metrics[0].value, 42.0);
    }

    #[test]
    fn a_failed_refresh_shows_the_last_good_reading() {
        let service = UsageService::new();
        let good = UsageProvider {
            id: "fixture".into(),
            label: "Example feed".into(),
            status: UsageProviderStatus::Ok,
            scope: "test".into(),
            note: "fine".into(),
            metrics: vec![UsageMetric::plain("Requests", 1.0, MetricUnit::Count)],
        };
        assert_eq!(service.with_stale_fallback(good.clone()), good);
        let bad = note_error("fixture", "Example feed", "test", "boom");
        let shown = service.with_stale_fallback(bad);
        assert_eq!(shown.status, UsageProviderStatus::Ok);
        assert_eq!(shown.note, "fine (Showing the last successful reading; the latest refresh failed.)");
        // A provider with no history stays an error.
        let other = note_error("cursor", "Cursor", "s", "boom");
        assert_eq!(service.with_stale_fallback(other.clone()), other);
    }
}
