//! `/api/hosted/*`: the owner's hosted agents and provider connections,
//! forwarded to hive-agentd on the private network.
//!
//! Owner only, for reads as well as writes: the session (+ CSRF header) or a
//! NIP-98 owner signature. Paired devices and bearer credentials are refused.
//! hive-api adds the agentd bearer token; agent private keys and provider
//! API keys stay in agentd and never pass back through here.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use super::fail;
use super::guard::{authorize_owner_read, authorize_write, Req};
use crate::auth::gate::{WriteAuth, WriteNeed};
use crate::state::AppState;

/// How to reach hive-agentd.
#[derive(Debug)]
pub struct AgentdClient {
    /// Base URL, e.g. `http://agentd:3300`.
    pub base_url: String,
    /// Shared bearer token.
    pub token: String,
    /// HTTP client.
    pub client: reqwest::Client,
}

impl AgentdClient {
    /// From `HIVE_AGENTD_URL` and `HIVE_AGENTD_TOKEN_FILE`; `None` (feature off)
    /// unless both are set.
    pub fn from_env() -> Result<Option<Arc<Self>>, String> {
        let get = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (Some(base_url), Some(token_file)) = (get("HIVE_AGENTD_URL"), get("HIVE_AGENTD_TOKEN_FILE")) else {
            return Ok(None);
        };
        let token = std::fs::read_to_string(&token_file)
            .map_err(|e| format!("HIVE_AGENTD_TOKEN_FILE: {e}"))?
            .trim()
            .to_string();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Some(Arc::new(Self { base_url: base_url.trim_end_matches('/').to_string(), token, client })))
    }
}

/// agentd's capability report for the public handshake:
/// `{available, capabilities, providerKinds}`. An agentd from before
/// `/capabilities` is available with no named capabilities.
pub async fn hosted_capabilities(state: &AppState) -> serde_json::Value {
    let Some(agentd) = state.agentd.clone() else {
        return serde_json::json!({ "available": false });
    };
    // `/api/setup/status` is public and clients check it before sending
    // credentials, so agentd is asked at most once per window (one request in
    // flight; callers wait for it). Failures are kept briefly too, so a slow
    // agentd cannot be made to absorb one 5 s request per anonymous call.
    static CACHE: CapabilityCache = tokio::sync::Mutex::const_new(None);
    cached_capabilities(&CACHE, &agentd).await
}

type CapabilityCache = tokio::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>>;

async fn cached_capabilities(cache: &CapabilityCache, agentd: &AgentdClient) -> serde_json::Value {
    let mut cache = cache.lock().await;
    if let Some((at, value)) = cache.as_ref() {
        let ttl = if value["available"] == true { CAPABILITIES_TTL } else { CAPABILITIES_FAILURE_TTL };
        if at.elapsed() < ttl {
            return value.clone();
        }
    }
    let value = fetch_capabilities(agentd).await;
    *cache = Some((std::time::Instant::now(), value.clone()));
    value
}

/// How long a successful agentd capability answer is reused.
const CAPABILITIES_TTL: std::time::Duration = std::time::Duration::from_secs(30);
/// How long a failed one is reused before agentd is asked again.
const CAPABILITIES_FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

async fn fetch_capabilities(agentd: &AgentdClient) -> serde_json::Value {
    use serde_json::json;
    let request = agentd
        .client
        .get(format!("{}/capabilities", agentd.base_url))
        .bearer_auth(&agentd.token)
        .timeout(std::time::Duration::from_secs(5));
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let list = |key: &str| {
                body.get(key)
                    .and_then(serde_json::Value::as_array)
                    .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>())
                    .unwrap_or_default()
            };
            json!({ "available": true, "capabilities": list("capabilities"), "providerKinds": list("providerKinds") })
        }
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
            json!({ "available": true, "capabilities": [], "providerKinds": [] })
        }
        Ok(response) => {
            tracing::warn!(status = %response.status(), "agentd capabilities refused");
            json!({ "available": false })
        }
        Err(error) => {
            tracing::warn!(%error, "agentd unreachable");
            json!({ "available": false })
        }
    }
}

/// Paths agentd serves to the owner; anything else is not forwarded.
fn allowed(rest: &str) -> bool {
    let parts: Vec<&str> = rest.split('/').collect();
    let id_ok = |s: &str| !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    match parts.as_slice() {
        ["agents"] | ["providers"] => true,
        ["agents", id] | ["providers", id] => id_ok(id),
        ["agents", id, action] => id_ok(id) && matches!(*action, "authorize" | "start" | "stop"),
        // A subscription connection's sign-in check (agentd `provider-check-v1`).
        ["providers", id, "check"] => id_ok(id),
        _ => false,
    }
}

/// Any method on `/api/hosted/{*rest}`.
pub async fn proxy(
    State(state): State<AppState>,
    Path(rest): Path<String>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    let auth = if method == Method::GET {
        authorize_owner_read(&state, &req).await
    } else {
        authorize_write(&state, &req, WriteNeed::Owner).await
    };
    if let WriteAuth::Err { status, error } = auth {
        return fail(status, error);
    }
    let Some(agentd) = state.agentd.clone() else {
        return fail(404, "agent hosting is not set up on this server");
    };
    if !allowed(&rest) || uri.query().is_some() {
        return fail(404, "not found");
    }
    let request =
        agentd.client.request(method.clone(), format!("{}/{rest}", agentd.base_url)).bearer_auth(&agentd.token);
    let request = if body.is_empty() {
        request
    } else {
        request.header(reqwest::header::CONTENT_TYPE, "application/json").body(body)
    };
    const MAX_REPLY: usize = 2 * 1024 * 1024;
    match request.send().await {
        Ok(mut response) => {
            let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut bytes = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_REPLY => bytes.extend_from_slice(&chunk),
                    Ok(None) => break,
                    _ => return fail(502, "the agent host sent an unreadable answer"),
                }
            }
            (
                status,
                [
                    (axum::http::header::CONTENT_TYPE, "application/json"),
                    (axum::http::header::CACHE_CONTROL, "no-store"),
                    (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "agentd unreachable");
            fail(502, "the agent host is not responding")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::allowed;

    #[tokio::test]
    async fn capabilities_are_fetched_once_per_window_even_when_concurrent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().route(
            "/capabilities",
            axum::routing::get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    axum::Json(serde_json::json!({ "capabilities": ["agents-v1"], "providerKinds": ["anthropic"] }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let agentd = Arc::new(super::AgentdClient {
            base_url: format!("http://{addr}"),
            token: "t".repeat(32),
            client: reqwest::Client::new(),
        });
        let cache = Arc::new(super::CapabilityCache::const_new(None));
        let mut tasks = Vec::new();
        for _ in 0..10 {
            let (cache, agentd) = (cache.clone(), agentd.clone());
            tasks.push(tokio::spawn(async move { super::cached_capabilities(&cache, &agentd).await }));
        }
        for task in tasks {
            let value = task.await.unwrap();
            assert_eq!(value["available"], serde_json::json!(true));
            assert_eq!(value["capabilities"], serde_json::json!(["agents-v1"]));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one agentd request for ten status calls");
        // An expired entry is refreshed.
        *cache.lock().await = Some((
            std::time::Instant::now() - super::CAPABILITIES_TTL - std::time::Duration::from_secs(1),
            serde_json::json!({ "available": true }),
        ));
        super::cached_capabilities(&cache, &agentd).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_unreachable_agentd_is_cached_briefly_as_unavailable() {
        let agentd = super::AgentdClient {
            base_url: "http://127.0.0.1:9".into(),
            token: "t".repeat(32),
            client: reqwest::Client::new(),
        };
        let cache = super::CapabilityCache::const_new(None);
        assert_eq!(super::cached_capabilities(&cache, &agentd).await, serde_json::json!({ "available": false }));
        let (at, _) = cache.lock().await.clone().unwrap();
        assert!(at.elapsed() < super::CAPABILITIES_FAILURE_TTL);
    }

    #[test]
    fn only_owner_paths_are_forwarded() {
        for ok in [
            "agents",
            "providers",
            "agents/abc123",
            "agents/abc123/authorize",
            "providers/my-openai",
            "providers/claude/check",
        ] {
            assert!(allowed(ok), "{ok}");
        }
        for bad in [
            "health",
            "agents/../health",
            "agents/a/b/c",
            "agents/a/delete",
            "",
            "agents/",
            "agents/a%2F",
            "providers/a/start",
            "providers//check",
            "agents/a/check",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }
}
