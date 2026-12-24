//! `/api/usage`, `/api/gx10/system`, `/api/version`, `/api/chat/config`,
//! `/api/agents`, `/api/channels/{id}/members`.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use super::fail;
use crate::agent_tiles::{agent_quotas, uses_from_rows, AgentTiles};
use crate::agents::list_agent_statuses;
use crate::db::load::list_channel_members;
use crate::gx10::get_gx10_system_activity;
use crate::jstime::now_ms;
use crate::state::AppState;
use crate::version;

/// `GET /api/usage[?fresh=1]`.
pub async fn get_usage(State(state): State<AppState>, Query(params): Query<Vec<(String, String)>>) -> Response {
    let fresh = params.iter().find(|(k, _)| k == "fresh").is_some_and(|(_, v)| v == "1");
    let payload = state.usage.get(&state.config, fresh).await;
    (StatusCode::OK, Json(payload)).into_response()
}

/// `GET /api/gx10/system`.
pub async fn get_gx10(State(state): State<AppState>) -> Response {
    let activity = get_gx10_system_activity(&state.config.ui_base_url, now_ms()).await;
    (StatusCode::OK, Json(activity)).into_response()
}

/// `GET /api/version`.
pub async fn get_version() -> Response {
    (StatusCode::OK, Json(version::current())).into_response()
}

/// `GET /api/setup/status` once the server has an owner: the public
/// handshake (see `setup::status_body`). Open without a credential.
pub async fn get_setup_status(State(state): State<AppState>) -> Response {
    use crate::setup::{self, OwnerSource, SetupPaths};
    let paths = SetupPaths::new(&state.config.state_base);
    let source = match setup::read_owner(&paths).await {
        Ok(Some(_)) => OwnerSource::Claim,
        _ => OwnerSource::Config,
    };
    let install = setup::install_pubkey(&paths).await;
    let hosted = super::hosted_routes::hosted_capabilities(&state).await;
    let body = setup::status_body(
        setup::ServeMode::Normal,
        install,
        Some(&state.config.owner_pubkey),
        source,
        state.config.require_auth,
        hosted,
    );
    super::json_no_store(StatusCode::OK, &body)
}

/// `GET /api/chat/config`: what the apps need to talk to the relay. No key
/// material.
pub async fn get_chat_config(State(state): State<AppState>) -> Response {
    let aliases = super::auth_routes::owner_aliases(&state).await.unwrap_or_default();
    let cfg = &state.config;
    (
        StatusCode::OK,
        Json(json!({
            "ownerPubkey": cfg.owner_pubkey,
            "nip98EventsUrl": cfg.nip98_events_url,
            "relayUrl": cfg.relay_url,
            "mediaHost": cfg.relay_host,
            "ownerAliases": aliases,
            "coreAgents": cfg.core_agents,
            "usageConfigured": cfg.usage_source_url.is_some(),
        })),
    )
        .into_response()
}

/// `GET /api/agents`.
pub async fn get_agents(State(state): State<AppState>) -> Response {
    match list_agent_statuses(state.relay.as_ref(), &state.config, state.units.as_ref()).await {
        Ok(agents) => (StatusCode::OK, Json(json!({ "agents": agents }))).into_response(),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/agent-tiles`: pool readings for roster agents and recipient use
/// counts. Either part is empty when unavailable, so tiles fall back to
/// their plain look and local order.
pub async fn get_agent_tiles(State(state): State<AppState>) -> Response {
    let roster = match &state.config.agent_pools_file {
        Some(path) => tokio::fs::read_to_string(path).await.ok(),
        None => None,
    };
    let usage = match (&roster, &state.config.usage_source_url) {
        (Some(_), Some(_)) => Some(state.usage.get(&state.config, false).await),
        _ => None,
    };
    let now = now_ms();
    let agents = roster.as_deref().map(|r| agent_quotas(r, usage.as_ref(), now)).unwrap_or_default();
    let uses = state
        .recipient_uses
        .get(now_ms, || state.relay.recipient_use_rows())
        .await
        .map(|cached| uses_from_rows(&cached.value))
        .unwrap_or_default();
    super::json_no_store(StatusCode::OK, &AgentTiles { agents, uses })
}

/// `GET /api/channels/{id}/members`.
pub async fn get_members(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match list_channel_members(state.relay.as_ref(), &state.config, &id).await {
        Ok(members) => (StatusCode::OK, Json(json!({ "members": members }))).into_response(),
        Err(error) if error.0.contains("invalid uuid") => fail(400, error),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/working-agents`: live work, separate from triage status.
pub async fn get_working_agents(State(state): State<AppState>) -> Response {
    match crate::working::snapshot(state.relay.as_ref(), now_ms()).await {
        Ok(snapshot) => super::json_no_store(StatusCode::OK, &snapshot),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/changes?cursor=<opaque>`: holds up to 25 seconds, with no-store.
pub async fn get_changes(State(state): State<AppState>, Query(params): Query<Vec<(String, String)>>) -> Response {
    let cursor = params.iter().find(|(k, _)| k == "cursor").map(|(_, v)| v.as_str()).unwrap_or("");
    if !cursor.is_empty() && (cursor.len() != 64 || !crate::hex_id::is_hex64(cursor)) {
        return fail(400, "invalid change cursor");
    }
    match state.changes.wait(&state, cursor).await {
        Ok(snapshot) => super::json_no_store(StatusCode::OK, &snapshot),
        Err(_) => fail(503, "changes temporarily unavailable"),
    }
}
