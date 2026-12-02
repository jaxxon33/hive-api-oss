//! The Hive owner tools: channel canvas and thread reaction reads, the people
//! and DM lookups behind New DM and member editing, and agent restart.
//!
//! All reads. hive-api still publishes nothing: reactions, DM opens and
//! membership changes are signed on the device and posted to the relay.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use serde_json::{json, Map, Value};

use super::guard::{authorize_media_read, authorize_owner_read, authorize_write, Req};
use super::{fail, json_no_store};
use crate::agents::restart_agent;
use crate::auth::gate::{WriteAuth, WriteNeed};
use crate::db::load::{dm_participants, find_dm, list_people, load_channel_canvas, load_thread_reactions};
use crate::jstime::now_ms;
use crate::state::AppState;

fn first_param(params: &[(String, String)], name: &str) -> Option<String> {
    params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

fn bad_input(message: &str) -> bool {
    message.contains("must be 64 hex") || message.contains("invalid uuid")
}

/// `GET /api/channels/{id}/canvas` → `{content, updatedAt}`. Any paired device,
/// the owner session or NIP-98 owner. 404 for a channel that is missing,
/// deleted, or not readable by the owner.
pub async fn get_canvas(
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
    match load_channel_canvas(state.relay.as_ref(), &id).await {
        Ok(Some(canvas)) => json_no_store(StatusCode::OK, &canvas),
        Ok(None) => fail(404, "channel not found"),
        Err(error) if bad_input(&error.0) => fail(400, error),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/reactions?root=<hex>` → `{items:[{eventId,pubkey,emoji,reactionEventId}], truncated}`.
/// Same read auth as the canvas.
pub async fn get_reactions(
    State(state): State<AppState>,
    Query(params): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_media_read(&state, &req).await {
        return fail(status, error);
    }
    let root = first_param(&params, "root").unwrap_or_default();
    match load_thread_reactions(state.relay.as_ref(), &root).await {
        Ok(reactions) => json_no_store(StatusCode::OK, &reactions),
        Err(error) if bad_input(&error.0) => fail(400, error),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/people` → `{members:[{pubkey,role,label,isAgent}]}`: relay members
/// except the owner and archived agents. Owner session or NIP-98 only: a
/// paired device's grant covers triage, not the member directory.
pub async fn get_people(State(state): State<AppState>, headers: HeaderMap, method: Method, uri: Uri) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_owner_read(&state, &req).await {
        return fail(status, error);
    }
    match list_people(state.relay.as_ref(), &state.config).await {
        Ok(members) => json_no_store(StatusCode::OK, &json!({ "members": members })),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/dms?participants=<hex>,<hex>` (the other members, 1–8) →
/// `{channelId, hidden}`: the DM a kind-41010 for the owner plus them would
/// open (null when none). Owner only, like `/api/people`.
pub async fn get_dms(
    State(state): State<AppState>,
    Query(params): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_owner_read(&state, &req).await {
        return fail(status, error);
    }
    let raw = first_param(&params, "participants").unwrap_or_default();
    let others: Vec<String> = raw.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect();
    let participants = match dm_participants(&state.config, &others) {
        Ok(participants) => participants,
        Err(error) => return fail(400, error),
    };
    match find_dm(state.relay.as_ref(), &participants).await {
        Ok(lookup) => json_no_store(StatusCode::OK, &lookup),
        Err(error) => fail(500, error),
    }
}

/// `POST /api/agents/{name}/restart` with `{}` → `{restarted:true, name, unit}`.
/// Always the owner (session + CSRF header, or NIP-98), even with "require
/// sign-in" off; devices are refused. Nothing runs unless every check passes.
pub async fn post_restart(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    if let WriteAuth::Err { status, error } = authorize_write(&state, &req, WriteNeed::Owner).await {
        return fail(status, error);
    }
    if !serde_json::from_slice::<Map<String, Value>>(&body).is_ok_and(|object| object.is_empty()) {
        return fail(400, "expected an empty JSON object");
    }
    match restart_agent(&state.config, state.units.as_ref(), &state.restarts, &name, now_ms()).await {
        Ok(unit) => json_no_store(StatusCode::OK, &json!({ "restarted": true, "name": name, "unit": unit })),
        Err((status, error)) => fail(status, error),
    }
}
