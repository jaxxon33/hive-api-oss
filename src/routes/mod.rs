//! The HTTP routes. Paths, methods, query parameters, status codes and JSON
//! shapes follow buzz-ui's `app/api/**/route.ts`.

pub mod api_schema;
pub mod auth_routes;
mod desktop_routes;
mod display_routes;
mod drive_routes;
pub mod guard;
mod history_routes;
pub mod hosted_routes;
mod jobs_routes;
mod media_routes;
mod misc;
mod push_routes;
mod relay_routes;
mod titles_routes;
mod tools_routes;
mod triage_routes;
mod web_routes;

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::Mutex;

use crate::config::Config;
use crate::error::ApiError;
use crate::state::AppState;

/// Build the router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/triage", get(triage_routes::get_triage).post(triage_routes::post_triage))
        .route("/api/triage/thread", get(triage_routes::get_thread))
        .route("/api/titles", get(titles_routes::get_titles))
        .route("/api/search", get(triage_routes::get_search))
        .route("/api/triage/proposals", post(triage_routes::post_proposals))
        .route("/api/triage/media", get(media_routes::get_media))
        .route("/api/triage/drive", get(drive_routes::get_video))
        .route("/api/triage/drive/poster", get(drive_routes::get_poster))
        .route("/api/triage/drive/stream/{ticket}", get(drive_routes::get_stream))
        .route("/api/auth/device", get(auth_routes::get_device).post(auth_routes::post_device))
        .route("/api/auth/devices", get(auth_routes::get_devices).post(auth_routes::post_devices))
        .route(
            "/api/auth/session",
            get(auth_routes::get_session)
                .post(auth_routes::post_session)
                .put(auth_routes::put_session)
                .delete(auth_routes::delete_session),
        )
        .route("/api/desktop", get(desktop_routes::get_desktop))
        .route("/api/desktop/frame", get(desktop_routes::get_frame))
        .route("/api/desktop/stop", post(desktop_routes::post_stop))
        .route("/api/desktop/resume", post(desktop_routes::post_resume))
        .route("/tv", get(display_routes::get_receiver))
        .route("/api/displays", get(display_routes::get_displays).post(display_routes::post_add))
        .route("/api/displays/receiver/start", post(display_routes::post_start))
        .route("/api/displays/receiver/beat", post(display_routes::post_beat))
        .route("/api/displays/content/{ticket}", get(display_routes::get_content))
        .route("/api/displays/media/{ticket}", get(display_routes::get_media))
        .route("/api/displays/{id}/{action}", post(display_routes::post_display))
        .route("/api/jobs", get(jobs_routes::get_jobs))
        .route("/api/jobs/{id}/enabled", post(jobs_routes::post_enabled))
        .route("/api/routines", get(jobs_routes::get_routines))
        .route("/api/routines/{id}", get(jobs_routes::get_routine_lookup))
        .route("/api/usage", get(misc::get_usage))
        .route("/api/history", get(history_routes::get_history))
        .route("/api/history/summary", get(history_routes::get_summary))
        .route("/api/history/recommend", get(history_routes::get_recommend))
        .route("/api/gx10/system", get(misc::get_gx10))
        .route("/api/version", get(misc::get_version))
        .route("/api/setup/status", get(misc::get_setup_status))
        .route("/api/chat/config", get(misc::get_chat_config))
        .route("/api/agents", get(misc::get_agents))
        .route("/api/agent-tiles", get(misc::get_agent_tiles))
        .route("/api/agents/{name}/restart", post(tools_routes::post_restart))
        .route("/api/channels/{id}/canvas", get(tools_routes::get_canvas))
        .route("/api/reactions", get(tools_routes::get_reactions))
        .route("/api/people", get(tools_routes::get_people))
        .route("/api/dms", get(tools_routes::get_dms))
        .route("/api/changes", get(misc::get_changes))
        .route("/api/push/register", post(push_routes::post_register))
        .route("/api/push/unregister", post(push_routes::post_unregister))
        .route("/api/push/test", post(push_routes::post_test))
        .route("/api/hosted/{*rest}", axum::routing::any(hosted_routes::proxy))
        .route("/api/relay/{action}", axum::routing::any(relay_routes::forward))
        .route("/hive", get(web_routes::redirect))
        .route("/hive/", get(web_routes::index))
        .route("/hive/{*path}", get(web_routes::file))
        .route("/api/working-agents", get(misc::get_working_agents))
        .route("/api/channels/{id}/members", get(misc::get_members))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_auth))
        .with_state(state)
}

/// Paths open without a credential under `HIVE_REQUIRE_AUTH`: the version
/// and setup-status handshakes and the sign-in / pairing flows (each has its
/// own checks).
fn open_path(path: &str) -> bool {
    // `/api/titles` authenticates itself. The outer gate only accepts an owner
    // signature, and an agent's own key would be refused before the handler
    // could check channel access.
    // A Drive stream's ticket is its credential: players cannot sign requests.
    // The web app's files hold no data, `/api/relay/` always checks the
    // owner session itself before reading a large upload, and
    // `/api/triage/proposals` always checks its own proposal bearer token.
    path == "/api/version"
        || path == "/hive"
        || path.starts_with("/hive/")
        || path.starts_with("/api/relay/")
        || path == "/api/setup/status"
        || path == "/api/titles"
        || path == "/api/triage/proposals"
        || path.starts_with("/api/auth/")
        || path.starts_with(drive_routes::STREAM_PREFIX)
        || display_routes::open_path(path)
}

/// `HIVE_REQUIRE_AUTH`: every other route needs the owner or a paired device,
/// reads included. Off by default (a deployment with an existing owner relies on the
/// long-standing tailnet-only behaviour).
async fn require_auth(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Config { require_auth, auth_report, .. } = *state.config;
    if !(require_auth || auth_report) || open_path(request.uri().path()) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1024 * 1024).await else {
        return fail(413, "request body too large");
    };
    let req = guard::Req { headers: &parts.headers, method: &parts.method, uri: &parts.uri, body: &bytes };
    if let crate::auth::gate::WriteAuth::Err { status, error } = guard::authorize_any_reader(&state, &req).await {
        if require_auth {
            return fail(status, error);
        }
        report_refusal(&parts, &error);
    }
    next.run(axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes))).await
}

/// Most different callers logged in report mode.
const MAX_REPORTED: usize = 200;

/// Log a caller that `HIVE_REQUIRE_AUTH=1` would refuse, once per route and
/// program. The query is left out: it can hold a search or a thread id.
fn report_refusal(parts: &axum::http::request::Parts, error: &str) {
    static SEEN: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());
    let route: String = parts.uri.path().split('/').take(4).collect::<Vec<_>>().join("/").chars().take(80).collect();
    let agent = parts.headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("none");
    let caller = (route, agent.chars().take(120).collect::<String>());
    let mut seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if seen.len() >= MAX_REPORTED || !seen.insert(caller.clone()) {
        return;
    }
    tracing::warn!(route = ?caller.0, program = ?caller.1, reason = error, "HIVE_REQUIRE_AUTH=1 would refuse this caller");
}

/// `Cache-Control: no-store`, as buzz-ui sets on most JSON.
pub(crate) fn no_store() -> [(header::HeaderName, HeaderValue); 1] {
    [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))]
}

/// A JSON body with a status and `no-store`.
pub(crate) fn json_no_store<T: Serialize>(status: StatusCode, body: &T) -> Response {
    (status, no_store(), axum::Json(body)).into_response()
}

/// `jsonError(error, status)`. The text of a server fault (500) can name
/// tables, files or addresses, so it goes to the log and the caller gets a
/// plain sentence.
pub(crate) fn fail(status: u16, message: impl std::fmt::Display) -> Response {
    if status == 500 {
        tracing::error!(error = %crate::error::redact_secret_values(&message.to_string()), "request failed");
        return ApiError::new(500, "The server had a problem. Its log has the details.").into_response();
    }
    ApiError::new(status, message).into_response()
}
