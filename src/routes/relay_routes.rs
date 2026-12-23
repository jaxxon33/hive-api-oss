//! `/api/relay/*`: hands the web app's signed events to the relay.
//!
//! The apps post to the relay themselves. A browser cannot when the relay is
//! on another origin, so these three routes pass its request on unchanged:
//! `POST events`, `POST query` and `PUT upload`. hive-api signs nothing here
//! and adds no authority: the relay checks the owner's signature, which is
//! made for the relay's own URL and arrives in `x-relay-authorization`. The
//! owner session is required as well, so this is not an open proxy, and the
//! destinations come only from configuration.

use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;

use super::fail;
use crate::auth::gate::{authorize_owner_write, WriteAuth, WriteNeed};
use crate::auth::store::read_auth_store;
use crate::config::Config;
use crate::jstime::now_ms;
use crate::state::AppState;

/// The relay's own credential, apart from `Authorization` (hive-api's).
const RELAY_AUTH: &str = "x-relay-authorization";
/// Largest signed event or lookup.
const MAX_EVENT: usize = 512 * 1024;
/// Largest attachment, as in the apps.
const MAX_UPLOAD: usize = 50 * 1024 * 1024;
/// Largest relay answer passed back.
const MAX_REPLY: usize = 1024 * 1024;

fn client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(120))
                .build()
                .ok()
        })
        .as_ref()
}

/// Where a route goes on the configured relay, and the largest body it takes.
fn target(config: &Config, action: &str, method: &Method) -> Option<(reqwest::Url, usize)> {
    match (action, method.as_str()) {
        ("events", "POST") => Some((config.nip98_events_url.parse().ok()?, MAX_EVENT)),
        ("query", "POST") => {
            let mut url: reqwest::Url = config.nip98_events_url.parse().ok()?;
            let base = url.path().strip_suffix("/events")?.to_string();
            url.set_path(&format!("{base}/query"));
            Some((url, MAX_EVENT))
        }
        ("upload", "PUT") => {
            let http = match config.relay_url.split_once("://")? {
                ("wss" | "https", rest) => format!("https://{rest}"),
                ("ws" | "http", rest) => format!("http://{rest}"),
                _ => return None,
            };
            let mut url: reqwest::Url = http.parse().ok()?;
            let path = format!("{}/upload", url.path().trim_end_matches('/'));
            url.set_path(&path);
            url.set_query(None);
            Some((url, MAX_UPLOAD))
        }
        _ => None,
    }
}

async fn owner_session(state: &AppState, headers: &HeaderMap) -> Result<(), Box<Response>> {
    let store = read_auth_store(&state.config.auth_store_path()).await.map_err(|error| Box::new(fail(500, error)))?;
    match authorize_owner_write(headers, &store, WriteNeed::Owner, now_ms()) {
        WriteAuth::Ok { .. } => Ok(()),
        WriteAuth::Err { status, error } => Err(Box::new(fail(status, error))),
    }
}

/// `POST /api/relay/events`, `POST /api/relay/query`, `PUT /api/relay/upload`.
pub async fn forward(State(state): State<AppState>, Path(action): Path<String>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    // Before reading the body, so nobody else can make the server hold 50 MB.
    if let Err(response) = owner_session(&state, &parts.headers).await {
        return *response;
    }
    let Some((url, limit)) = target(&state.config, &action, &parts.method) else {
        return fail(404, "not found");
    };
    let signed = parts
        .headers
        .get(RELAY_AUTH)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.starts_with("Nostr ") && v.len() <= 16 * 1024);
    let Some(signed) = signed else {
        return fail(400, "a signature for the relay is required");
    };
    let Ok(body) = axum::body::to_bytes(body, limit).await else {
        return fail(413, "that is too large to send");
    };
    let Some(client) = client() else {
        return fail(500, "could not build the relay client");
    };
    let mut upstream = client.request(parts.method, url).header(header::AUTHORIZATION, signed);
    for name in ["content-type", "x-sha-256"] {
        if let Some(value) = parts.headers.get(name) {
            upstream = upstream.header(name, value);
        }
    }
    let mut reply = match upstream.body(body).send().await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(error = %error.without_url(), "relay unreachable");
            return fail(502, "The relay is not responding. Your draft is saved.");
        }
    };
    let status = StatusCode::from_u16(reply.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut bytes = Vec::new();
    loop {
        match reply.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_REPLY => bytes.extend_from_slice(&chunk),
            Ok(None) => break,
            _ => return fail(502, "The relay sent an unreadable answer. Your draft is saved."),
        }
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // Tells the page this status is the relay's, not its own sign-in failing.
        .header("x-hive-relay", "1")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| fail(500, "could not build the response"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_the_configured_relay_only() {
        let mut config = Config::for_tests("/nowhere".into());
        config.nip98_events_url = "https://relay.example.test/x/events".into();
        config.relay_url = "wss://relay.example.test/x/".into();
        let go = |action: &str, method: Method| target(&config, action, &method).map(|(url, _)| url.to_string());
        assert_eq!(go("events", Method::POST).as_deref(), Some("https://relay.example.test/x/events"));
        assert_eq!(go("query", Method::POST).as_deref(), Some("https://relay.example.test/x/query"));
        assert_eq!(go("upload", Method::PUT).as_deref(), Some("https://relay.example.test/x/upload"));
        assert_eq!(go("events", Method::GET), None);
        assert_eq!(go("upload", Method::POST), None);
        assert_eq!(go("admin", Method::POST), None);
        config.nip98_events_url = String::new();
        config.relay_url = String::new();
        assert!(target(&config, "events", &Method::POST).is_none());
        assert!(target(&config, "upload", &Method::PUT).is_none());
    }
}
