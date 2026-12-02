//! `/api/desktop`, `/api/desktop/frame`, `/api/desktop/stop`,
//! `/api/desktop/resume`: the agent desktop live view and its Stop button.
//! Every route authenticates before it touches SSH or the frame cache.

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use super::guard::{authorize_desktop_stop_request, authorize_desktop_view, authorize_write, Req};
use super::{fail, json_no_store};
use crate::auth::gate::{WriteAuth, WriteNeed};
use crate::desktop::{DesktopError, FrameOutcome, FrameView};
use crate::jstime::iso_ms;
use crate::state::AppState;

fn error_response(error: DesktopError) -> Response {
    let (status, body) = match error {
        DesktopError::Disabled => (StatusCode::SERVICE_UNAVAILABLE, json!({"error": "desktop view is not configured"})),
        DesktopError::Unavailable(message) => {
            (StatusCode::BAD_GATEWAY, json!({"error": message, "code": "unavailable"}))
        }
        DesktopError::Refused { code, retry_after_ms } => {
            let status = match code.as_str() {
                "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
                "busy" => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_GATEWAY,
            };
            (
                status,
                json!({"error": format!("the desktop refused: {code}"), "code": code, "retry_after_ms": retry_after_ms}),
            )
        }
        DesktopError::Stale => (
            StatusCode::CONFLICT,
            json!({"error": "the desktop changed since you looked; refresh and decide again", "code": "stale_owner_request"}),
        ),
        DesktopError::ControlInProgress => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "a stop or resume is in progress", "code": "control_in_progress"}),
        ),
        DesktopError::ResumeUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "resume is not available here; the owner resumes on the desktop host", "code": "resume_unavailable"}),
        ),
        DesktopError::Busy => {
            (StatusCode::TOO_MANY_REQUESTS, json!({"error": "too many stop or resume calls at once", "code": "busy"}))
        }
        DesktopError::UnknownOutcome { observed } => (
            StatusCode::GATEWAY_TIMEOUT,
            json!({
                "error": "the desktop did not confirm; its outcome is unknown",
                "outcome": "unknown",
                "observed_state": observed,
            }),
        ),
        DesktopError::Superseded => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "the desktop changed while reading; try again", "code": "superseded"}),
        ),
    };
    json_no_store(status, &body)
}

/// Header-safe form of the display identity.
fn display_header(frame: &FrameView) -> String {
    match &frame.display {
        None => "none".to_string(),
        Some(display) => display
            .instance_id
            .chars()
            .take(64)
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-') { c } else { '_' })
            .collect(),
    }
}

fn set(response: &mut Response, name: &'static str, value: impl ToString) {
    if let Ok(value) = HeaderValue::from_str(&value.to_string()) {
        response.headers_mut().insert(name, value);
    }
}

fn frame_response(outcome: FrameOutcome) -> Response {
    let mut response = match outcome {
        FrameOutcome::Frame(frame) => {
            let mut response = Response::new(Body::from(frame.jpeg.clone()));
            response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            set(&mut response, "x-desktop-epoch", &frame.epoch);
            set(&mut response, "x-desktop-gen", frame.gen);
            set(&mut response, "x-desktop-display", display_header(&frame));
            set(&mut response, "x-desktop-captured-at", iso_ms(frame.captured_at_ms));
            set(&mut response, "x-desktop-state", frame.state.as_str());
            set(&mut response, "x-desktop-frame-age-ms", frame.age_ms);
            set(&mut response, "x-desktop-width", frame.width);
            set(&mut response, "x-desktop-height", frame.height);
            response
        }
        FrameOutcome::Absent { state, reason } => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            if let Some(state) = state {
                set(&mut response, "x-desktop-state", state.as_str());
            }
            set(&mut response, "x-desktop-reason", reason);
            response
        }
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

/// State of the desktop for an owner or a device granted `desktop_view`.
pub async fn get_desktop(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_desktop_view(&state, &req).await {
        return fail(status, error);
    }
    if !state.desktop.enabled() {
        return json_no_store(StatusCode::OK, &json!({"enabled": false}));
    }
    match state.desktop.state().await {
        Ok(view) => {
            let mut body = serde_json::to_value(&view).unwrap_or_else(|_| json!({}));
            if let Some(origin) = &state.config.desktop_control_origin {
                body["control_origin"] = json!(origin);
            }
            json_no_store(StatusCode::OK, &body)
        }
        Err(error) => error_response(error),
    }
}

/// The current JPEG (or 204), same read auth as the state.
pub async fn get_frame(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_desktop_view(&state, &req).await {
        return fail(status, error);
    }
    match state.desktop.frame().await {
        Ok(outcome) => frame_response(outcome),
        Err(error) => error_response(error),
    }
}

/// Stop: the owner, or a triage device the owner granted `desktop_stop`.
/// Always authenticated, whatever `requireSession` says.
pub async fn post_stop(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    if let WriteAuth::Err { status, error } = authorize_desktop_stop_request(&state, &req).await {
        return fail(status, error);
    }
    match state.desktop.stop().await {
        Ok(outcome) => {
            let mut body = serde_json::to_value(&outcome).unwrap_or_else(|_| json!({}));
            body["ok"] = json!(true);
            json_no_store(StatusCode::OK, &body)
        }
        Err(error) => error_response(error),
    }
}

#[derive(Deserialize)]
struct ResumeBody {
    epoch: String,
    gen: u64,
}

/// Resume: owner only, carrying the epoch/gen the owner saw. A stale pair is
/// a 409 and is never retried with a fresher one.
pub async fn post_resume(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    if let WriteAuth::Err { status, error } = authorize_write(&state, &req, WriteNeed::Owner).await {
        return fail(status, error);
    }
    if state.desktop.enabled() && !state.desktop.resume_available() {
        return error_response(DesktopError::ResumeUnavailable);
    }
    let Ok(ResumeBody { epoch, gen }) = serde_json::from_slice::<ResumeBody>(&body) else {
        return fail(400, "expected {\"epoch\": <string>, \"gen\": <number>} from the state you saw");
    };
    if !crate::desktop::valid_epoch(&epoch) {
        return fail(400, "expected {\"epoch\": <string>, \"gen\": <number>} from the state you saw");
    }
    match state.desktop.resume(epoch, gen).await {
        Ok(outcome) => json_no_store(StatusCode::OK, &json!({"ok": true, "state": outcome.state})),
        Err(error) => error_response(error),
    }
}
