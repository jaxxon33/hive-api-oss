//! `GET /api/triage/drive*`: Google Drive videos linked in a thread, played
//! through hive-api so they can stay private (see [`crate::drive`]).

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::guard::{authorize_media_read, Req};
use super::{fail, json_no_store};
use crate::auth::gate::WriteAuth;
use crate::drive::{file_id, single_range, Drive, DriveVideo};
use crate::error::ApiError;
use crate::hex_id::assert_hex64;
use crate::state::AppState;

/// Path of the ticketed stream, which carries its own credential.
pub(super) const STREAM_PREFIX: &str = "/api/triage/drive/stream/";

#[derive(serde::Deserialize)]
pub struct VideoQuery {
    #[serde(default)]
    root: String,
    #[serde(default)]
    url: String,
}

/// Check the caller and that thread `root` links the file, then look it up.
async fn linked_video(
    state: &AppState,
    req: &Req<'_>,
    query: &VideoQuery,
) -> Result<(Arc<Drive>, DriveVideo), ApiError> {
    if let WriteAuth::Err { status, error } = authorize_media_read(state, req).await {
        return Err(ApiError::new(status, error));
    }
    let Some(drive) = state.drive.clone() else {
        return Err(ApiError::new(503, "Drive video is not configured"));
    };
    let root = assert_hex64(&query.root, "root id").map_err(|e| ApiError::new(400, e))?;
    let id = file_id(&query.url).ok_or_else(|| ApiError::new(400, "url must be a Google Drive file link"))?;
    match state.relay.thread_references_drive_file(&root, &id).await {
        Ok(true) => {}
        Ok(false) => return Err(ApiError::new(404, "no such video in this thread")),
        Err(error) => {
            tracing::error!(%error, "drive link check failed");
            return Err(ApiError::new(500, "The server had a problem. Its log has the details."));
        }
    }
    match drive.video(&id).await {
        Ok(Some(video)) => Ok((drive, video)),
        Ok(None) => Err(ApiError::new(404, "not a video, or its folder is not shared with Hive")),
        Err(error) => Err(ApiError::new(502, error)),
    }
}

/// `?root=<thread root>&url=<Drive link>`: the video's name, type and size,
/// and a path that plays it for a few hours.
pub async fn get_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<VideoQuery>,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    match linked_video(&state, &req, &query).await {
        Ok((drive, video)) => json_no_store(
            StatusCode::OK,
            &json!({
                "name": video.name,
                "mimeType": video.mime_type,
                "size": video.size,
                "stream": format!("{STREAM_PREFIX}{}", drive.issue(&video)),
            }),
        ),
        Err(error) => error.into_response(),
    }
}

/// Same query: the preview picture Google made for the video.
pub async fn get_poster(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<VideoQuery>,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    let (drive, video) = match linked_video(&state, &req, &query).await {
        Ok(found) => found,
        Err(error) => return error.into_response(),
    };
    match drive.poster(&video).await {
        Ok(Some((content_type, bytes))) => Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, "private, max-age=3600")
            .header("x-content-type-options", "nosniff")
            .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| fail(500, "could not build the response")),
        Ok(None) => fail(404, "no preview yet"),
        Err(error) => fail(502, error),
    }
}

/// The bytes behind a ticket, with ranges so players can seek. Nothing is
/// stored: each chunk goes straight on to the player.
pub async fn get_stream(State(state): State<AppState>, headers: HeaderMap, Path(ticket): Path<String>) -> Response {
    let Some(drive) = state.drive.clone() else {
        return fail(503, "Drive video is not configured");
    };
    let Some((id, mime_type)) = drive.redeem(&ticket) else {
        return fail(404, "this video link has expired");
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(single_range);
    stream(&drive, &id, &mime_type, range).await
}

/// Pass a file, or part of it, on to a player whose right to it was checked.
pub(super) async fn stream(drive: &Drive, id: &str, mime_type: &str, range: Option<&str>) -> Response {
    let upstream = match drive.open(id, range).await {
        Ok(response) => response,
        Err(error) => return fail(502, error),
    };
    let status = upstream.status();
    if !matches!(status.as_u16(), 200 | 206 | 416) {
        return fail(502, format!("Drive answered {status}"));
    }
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-content-type-options", "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox");
    if let Some(value) = upstream.headers().get(header::CONTENT_RANGE) {
        response = response.header(header::CONTENT_RANGE, value);
    }
    let body = if status == StatusCode::RANGE_NOT_SATISFIABLE {
        Body::empty()
    } else {
        if let Some(value) = upstream.headers().get(header::CONTENT_LENGTH) {
            response = response.header(header::CONTENT_LENGTH, value);
        }
        Body::from_stream(futures_util::stream::try_unfold(upstream, |mut upstream| async move {
            Ok::<_, reqwest::Error>(upstream.chunk().await?.map(|chunk| (chunk, upstream)))
        }))
    };
    response.body(body).unwrap_or_else(|_| fail(500, "could not build the response"))
}
