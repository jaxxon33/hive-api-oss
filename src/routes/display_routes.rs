//! `/tv` and `/api/displays*`: show a picture, video or page on a TV
//! (see [`crate::displays`] and `docs/DISPLAYS.md`).

use std::net::{IpAddr, SocketAddr};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::Extension;
use serde::Deserialize;
use serde_json::json;

use super::guard::{authorize_displays, authorize_write, Req};
use super::{fail, json_no_store};
use crate::auth::gate::{read_display_token, WriteAuth, WriteNeed};
use crate::auth::pairing::normalize_user_code;
use crate::displays::{link_item, pages, BeatBody, Item};
use crate::drive::{file_id, single_range};
use crate::error::ApiError;
use crate::hex_id::assert_hex64;
use crate::media::{content_type_for_ext, parse_media_url, raster_type, MAX_MEDIA_BYTES};
use crate::state::AppState;

/// Paths a display uses. Each carries its own credential (token or ticket).
pub(super) fn open_path(path: &str) -> bool {
    path == "/tv"
        || path.starts_with("/api/displays/receiver/")
        || path.starts_with("/api/displays/content/")
        || path.starts_with("/api/displays/media/")
}

fn page(html: impl Into<Body>, ancestors: &'static str) -> Response {
    let mut response = Response::new(html.into());
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(ancestors));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

fn done(result: Result<(), ApiError>) -> Response {
    match result {
        Ok(()) => json_no_store(StatusCode::OK, &json!({ "ok": true })),
        Err(error) => fail(error.status, error.message),
    }
}

// ---- The display's side -----------------------------------------------------

/// `/tv`: the page to open on a display.
pub async fn get_receiver() -> Response {
    page(pages::RECEIVER, "frame-ancestors 'none'")
}

/// A new display asks for a code.
pub async fn post_start(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Response {
    let key = match peer {
        Some(Extension(ConnectInfo(addr))) => {
            display_client(addr.ip(), state.config.display_trusted_proxy, &headers).to_string()
        }
        None => "unknown".to_string(),
    };
    match state.displays.try_start_for_client(&key) {
        Ok((token, code)) => json_no_store(StatusCode::OK, &json!({ "token": token, "code": code })),
        Err(error) => fail(error.status, error.message),
    }
}

// A configured single-hop proxy must overwrite X-Forwarded-For or append the
// real peer on the right. Never pick a caller-supplied address on the left.
fn display_client(peer: IpAddr, proxy: Option<IpAddr>, headers: &HeaderMap) -> IpAddr {
    let peer = peer.to_canonical();
    if Some(peer) != proxy.map(|ip| ip.to_canonical()) {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next()?.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .unwrap_or(peer)
}

/// A display calls in with what it is doing and hears what to show.
pub async fn post_beat(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(token) = read_display_token(&headers) else {
        return fail(401, "this display is not added");
    };
    let Ok(body) = serde_json::from_slice::<BeatBody>(&body) else {
        return fail(400, "request body must be JSON");
    };
    match state.displays.beat(&token, body).await {
        Ok(Some(reply)) => json_no_store(StatusCode::OK, &reply),
        Ok(None) => fail(401, "this display is not added"),
        Err(error) => fail(500, error),
    }
}

/// The page around a sent picture or video.
pub async fn get_content(State(state): State<AppState>, Path(ticket): Path<String>) -> Response {
    let html = state.displays.redeem(&ticket).and_then(|item| pages::content(&item, &ticket));
    let mut response = page(html.unwrap_or_else(|| pages::ENDED.to_string()), "frame-ancestors 'self'");
    response.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

/// The bytes behind a ticket.
pub async fn get_media(State(state): State<AppState>, headers: HeaderMap, Path(ticket): Path<String>) -> Response {
    match state.displays.redeem(&ticket) {
        Some(Item::Video { id, mime_type }) => {
            let Some(drive) = state.drive.clone() else {
                return fail(503, "Drive video is not configured");
            };
            let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(single_range);
            super::drive_routes::stream(&drive, &id, &mime_type, range).await
        }
        Some(Item::Image { key, content_type }) => {
            let Some(media) = state.media.clone() else {
                return fail(503, "media is not configured");
            };
            match media.get(&key).await {
                Ok(Some(blob)) if blob.bytes.len() <= MAX_MEDIA_BYTES => {
                    let stored = blob.content_type.as_str();
                    let safe_type = if let Some(raster) = raster_type(stored) {
                        raster
                    } else if stored.is_empty() || stored == "application/octet-stream" {
                        content_type.as_str()
                    } else {
                        return fail(404, "not an image");
                    };
                    Response::builder()
                        .header(header::CONTENT_TYPE, safe_type)
                        .header(header::CACHE_CONTROL, "private, no-store")
                        .header("x-content-type-options", "nosniff")
                        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox")
                        .body(Body::from(blob.bytes))
                        .unwrap_or_else(|_| fail(500, "could not build the response"))
                }
                Ok(Some(_)) => fail(502, "media is too large"),
                Ok(None) => fail(404, "image not found"),
                Err(error) => fail(502, error),
            }
        }
        Some(Item::Link { .. }) | None => fail(404, "nothing here any more"),
    }
}

// ---- The apps' side ---------------------------------------------------------

/// The displays and what is on them.
pub async fn get_displays(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_displays(&state, &req).await {
        return fail(status, error);
    }
    match state.displays.list().await {
        Ok(list) => json_no_store(StatusCode::OK, &list),
        Err(error) => fail(error.status, error.message),
    }
}

#[derive(Deserialize)]
struct ShowBody {
    url: String,
    /// Thread the item is in. Needed for private pictures and videos.
    #[serde(default)]
    root: Option<String>,
}

/// Work out what was tapped. Pictures and Drive videos are private, so they
/// must really be in the thread; anything else is a page the display opens.
async fn item_for(state: &AppState, body: &ShowBody) -> Result<(Item, String), ApiError> {
    let relay_media = parse_media_url(&body.url, &state.config.relay_host).ok();
    let drive_id = file_id(&body.url).filter(|_| state.drive.is_some());
    if relay_media.is_none() && drive_id.is_none() {
        return link_item(&body.url);
    }
    let root = assert_hex64(body.root.as_deref().unwrap_or_default(), "root id").map_err(|e| ApiError::new(400, e))?;
    let missing = |found: crate::error::Res<bool>| match found {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::new(404, "that isn't in this thread")),
        Err(error) => Err(ApiError::new(500, error)),
    };
    if let Some(media) = relay_media {
        missing(state.relay.thread_references_blob(&root, &media.sha256).await)?;
        if state.media.is_none() {
            return Err(ApiError::new(503, "media is not configured"));
        }
        let content_type = content_type_for_ext(&media.ext)
            .ok_or_else(|| ApiError::new(400, "only pictures, Drive videos and web pages can be shown"))?;
        return Ok((Item::Image { key: media.key(false), content_type: content_type.into() }, "a picture".into()));
    }
    let (Some(drive), Some(id)) = (&state.drive, drive_id) else { return link_item(&body.url) };
    missing(state.relay.thread_references_drive_file(&root, &id).await)?;
    match drive.video(&id).await {
        Ok(Some(video)) => Ok((Item::Video { id: video.id, mime_type: video.mime_type }, video.name)),
        Ok(None) => Err(ApiError::new(404, "not a video, or its folder is not shared with Hive")),
        Err(error) => Err(ApiError::new(502, error)),
    }
}

/// `{url, root?}`, `{}`, or `{name}` to a display: show, stop, off, rename, remove.
pub async fn post_display(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    // Using a display is a grant the owner can give a device; changing the list is not.
    let auth = match action.as_str() {
        "show" | "stop" | "off" => authorize_displays(&state, &req).await,
        "rename" | "remove" => authorize_write(&state, &req, WriteNeed::Owner).await,
        _ => return fail(404, "unknown action"),
    };
    if let WriteAuth::Err { status, error } = auth {
        return fail(status, error);
    }
    match action.as_str() {
        "show" => {
            let Ok(body) = serde_json::from_slice::<ShowBody>(&body) else {
                return fail(400, "expected {\"url\": <address>, \"root\": <thread>}");
            };
            match item_for(&state, &body).await {
                Ok((item, title)) => done(state.displays.show(&id, item, title).await),
                Err(error) => fail(error.status, error.message),
            }
        }
        "stop" => done(state.displays.stop(&id).await),
        "off" => done(state.displays.off(&id).await),
        "rename" => match serde_json::from_slice::<NameBody>(&body) {
            Ok(body) => done(state.displays.rename(&id, &body.name).await),
            Err(_) => fail(400, "expected {\"name\": <name>}"),
        },
        _ => done(state.displays.remove(&id).await),
    }
}

#[derive(Deserialize)]
struct NameBody {
    name: String,
}

#[derive(Deserialize)]
struct AddBody {
    code: String,
    #[serde(default)]
    name: String,
}

/// `{code, name}`: add the display showing that code (owner only).
pub async fn post_add(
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
    let Ok(body) = serde_json::from_slice::<AddBody>(&body) else {
        return fail(400, "expected {\"code\": <code>, \"name\": <name>}");
    };
    let code = match normalize_user_code(&body.code) {
        Ok(code) => code,
        Err(error) => return fail(400, error),
    };
    match state.displays.add(&code, &body.name).await {
        Ok(id) => json_no_store(StatusCode::OK, &json!({ "ok": true, "id": id })),
        Err(error) => fail(error.status, error.message),
    }
}

#[test]
fn only_the_configured_proxy_can_supply_the_final_hop() {
    let peer: IpAddr = "192.0.2.1".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.append("x-forwarded-for", "192.0.2.7".parse().unwrap());
    headers.append("x-forwarded-for", "192.0.2.8, ::ffff:192.0.2.9".parse().unwrap());
    assert_eq!(display_client(peer, Some(peer), &headers).to_string(), "192.0.2.9");
    assert_eq!(display_client(peer, None, &headers), peer);
    headers.append("x-forwarded-for", "invalid".parse().unwrap());
    assert_eq!(display_client(peer, Some(peer), &headers), peer);
}
