//! Job status reads and owner-authenticated schedule controls.
use super::{
    fail,
    guard::{authorize_media_read, authorize_write, Req},
    json_no_store,
};
use crate::{
    auth::gate::{WriteAuth, WriteNeed},
    state::AppState,
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde::Deserialize;

pub async fn get_jobs(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_media_read(&state, &req).await {
        return fail(status, error);
    }
    json_no_store(StatusCode::OK, &state.jobs.snapshot().await)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enabled {
    enabled: bool,
}
pub async fn post_enabled(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    if let WriteAuth::Err { status, error } = authorize_write(&state, &req, WriteNeed::Owner).await {
        return fail(status, error);
    }
    let Ok(Enabled { enabled }) = serde_json::from_slice(&body) else {
        return fail(400, "expected a boolean enabled field");
    };
    match state.jobs.set_enabled(&id, enabled).await {
        Ok(value) => json_no_store(StatusCode::OK, &value),
        Err((status, error)) => fail(status, error),
    }
}

/// `GET /api/routines/{id}` → `{id, state}`: one routine looked up exactly,
/// state `none` | `live` | `deleted` | `taken`. Read only.
pub async fn get_routine_lookup(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_media_read(&state, &req).await {
        return fail(status, error);
    }
    if crate::db::load::canonical_uuid(&id).is_none() {
        return fail(400, "expected a lowercase routine UUID");
    }
    match crate::db::load::lookup_routine(state.relay.as_ref(), &id).await {
        Ok(lookup) => json_no_store(StatusCode::OK, &lookup),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/routines` → `{routines:[...]}`: the owner's scheduled Buzz
/// workflows. Read only: apps create, pause and delete them by publishing
/// owner-signed events to the relay, never through hive-api.
pub async fn get_routines(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_media_read(&state, &req).await {
        return fail(status, error);
    }
    match crate::db::load::list_routines(state.relay.as_ref(), crate::jstime::now_ms()).await {
        Ok(routines) => json_no_store(StatusCode::OK, &serde_json::json!({ "routines": routines })),
        Err(error) => fail(500, error),
    }
}
