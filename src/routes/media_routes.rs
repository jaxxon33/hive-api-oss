//! `GET /api/triage/media`: a screenshot from a thread, for paired devices
//! (Apple TV) that cannot sign Blossom requests. New in hive-api.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;

use super::fail;
use super::guard::{authorize_media_read, Req};
use crate::auth::gate::WriteAuth;
use crate::hex_id::assert_hex64;
use crate::media::{content_type_for_ext, parse_media_url, raster_type, MAX_MEDIA_BYTES};
use crate::state::AppState;

fn first_param(params: &[(String, String)], name: &str) -> Option<String> {
    params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

/// `?root=<thread root>&url=<relay media URL>[&thumb=1]`. The URL's sha256
/// must appear in an event of that thread; the device token stays here.
pub async fn get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_media_read(&state, &req).await {
        return fail(status, error);
    }
    let Some(media) = state.media.clone() else {
        return fail(503, "media is not configured");
    };
    let root = match assert_hex64(&first_param(&params, "root").unwrap_or_default(), "root id") {
        Ok(root) => root,
        Err(error) => return fail(400, error),
    };
    let media_ref = match parse_media_url(&first_param(&params, "url").unwrap_or_default(), &state.config.relay_host) {
        Ok(media_ref) => media_ref,
        Err(error) => return fail(400, error),
    };
    let thumb = first_param(&params, "thumb").as_deref() == Some("1");
    match state.relay.thread_references_blob(&root, &media_ref.sha256).await {
        Ok(true) => {}
        Ok(false) => return fail(404, "no such image in this thread"),
        Err(error) => return fail(500, error),
    }
    let blob = match media.get(&media_ref.key(thumb)).await {
        Ok(Some(blob)) => blob,
        Ok(None) => return fail(404, "image not found"),
        Err(error) => return fail(502, error),
    };
    let fallback = if thumb { Some("image/jpeg") } else { content_type_for_ext(&media_ref.ext) };
    let stored = blob.content_type.as_str();
    let content_type = if let Some(raster) = raster_type(stored) {
        raster
    } else if stored.is_empty() || stored == "application/octet-stream" {
        match fallback {
            Some(guess) => guess,
            None => return fail(404, "not an image"),
        }
    } else {
        return fail(404, "not an image");
    };
    if blob.bytes.len() > MAX_MEDIA_BYTES {
        return fail(502, "media is too large");
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "private, max-age=86400")
        .header("x-content-type-options", "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox")
        .body(Body::from(blob.bytes))
        .unwrap_or_else(|_| fail(500, "could not build the response"))
}
