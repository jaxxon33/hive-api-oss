//! `/api/auth/device`, `/api/auth/devices`, `/api/auth/session`.

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use super::guard::{authorize_owner_read, authorize_write, Req};
use super::{fail, json_no_store};
use crate::auth::gate::{device_for, read_device_token, WriteAuth, WriteNeed};
use crate::auth::pairing::{
    approve_pairing, list_devices, normalize_user_code, pending_pairing, poll_pairing, revoke_device,
    set_desktop_grants, set_display_grant, start_pairing, DesktopGrants,
};
use crate::auth::session::{
    cleared_session_cookie, create_session, end_session, read_cookie, same_origin_write, session_cookie, session_valid,
    set_require_session,
};
use crate::auth::store::{mutate_auth, read_auth_store, AliasRecord, DeviceScope};
use crate::jstime::now_ms;
use crate::state::AppState;
use crate::triage::store::js_string;

fn json_body(body: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(body).map_err(|_| "request body must be JSON".to_string())
}

fn with_cookie(mut response: Response, cookie: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

/// For a paired device: is my token still valid, and what may I do?
pub async fn get_device(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let store = match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => store,
        Err(error) => return fail(500, error),
    };
    let token = read_device_token(&headers);
    match device_for(&store, token.as_deref()) {
        Some(device) => json_no_store(
            StatusCode::OK,
            &json!({ "paired": true,
                "id": device.id,
                "scope": device.scope,
                "label": device.label,
                "displays": device.displays,
            }),
        ),
        None => json_no_store(StatusCode::OK, &json!({ "paired": false })),
    }
}

/// Device pairing (device-flow style), called by the device itself:
/// `{ action: "start", label }` → `{ userCode, deviceCode, expiresAt }`;
/// `{ action: "poll", deviceCode }` → pending / expired / approved (+ token, once).
pub async fn post_device(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !same_origin_write(&headers) {
        return fail(403, "x-buzz-triage header required");
    }
    let body = match json_body(&body) {
        Ok(body) => body,
        Err(message) => return fail(400, message),
    };
    let file = state.config.auth_store_path();
    let now = now_ms();
    match body.get("action").and_then(Value::as_str) {
        Some("start") => match start_pairing(&js_string(body.get("label")), &file, now).await {
            Ok(started) => json_no_store(StatusCode::OK, &started),
            Err(error) => fail(400, error),
        },
        Some("poll") => match poll_pairing(&js_string(body.get("deviceCode")), &file, now).await {
            Ok(result) => json_no_store(StatusCode::OK, &result),
            Err(error) => fail(400, error),
        },
        _ => fail(400, "unknown action"),
    }
}

/// `desktopView` / `desktopStop` from an owner request: absent means off,
/// anything but a boolean is refused.
fn grants_from(body: &Value) -> Result<DesktopGrants, String> {
    let read = |name: &str| match body.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("{name} must be true or false")),
    };
    Ok(DesktopGrants { view: read("desktopView")?, stop: read("desktopStop")? })
}

/// The pubkeys counted as the owner in triage: configured aliases plus
/// owner-approved posting keys.
pub async fn owner_aliases(state: &AppState) -> crate::error::Res<Vec<String>> {
    let store = read_auth_store(&state.config.auth_store_path()).await?;
    let mut aliases = state.config.owner_aliases.clone();
    aliases.extend(store.owner_aliases.keys().cloned());
    aliases.sort();
    aliases.dedup();
    Ok(aliases)
}

/// Push the current aliases to the relay reader (startup and after changes).
pub async fn refresh_owner_aliases(state: &AppState) -> crate::error::Res<()> {
    let aliases = owner_aliases(state).await?;
    state.relay.set_owner_aliases(&aliases)
}

/// The owner's view of paired devices (signed-in session, or NIP-98).
/// `?pair=<code>` describes a pending pairing so they can confirm what they
/// approve.
pub async fn get_devices(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    if let WriteAuth::Err { status, error } = authorize_owner_read(&state, &req).await {
        return fail(status, error);
    }
    let store = match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => store,
        Err(error) => return fail(500, error),
    };
    let code = params.iter().find(|(k, _)| k == "pair").map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    if let Some(code) = code {
        let normalized = match normalize_user_code(code) {
            Ok(normalized) => normalized,
            Err(error) => return fail(400, error),
        };
        return match pending_pairing(&store, &normalized, now_ms()) {
            Some(pending) => json_no_store(StatusCode::OK, &json!({ "pending": pending })),
            None => fail(404, "no pending pairing with that code (it may have expired)"),
        };
    }
    let posters: Vec<Value> = store
        .owner_aliases
        .iter()
        .map(|(pubkey, record)| json!({ "pubkey": pubkey, "label": record.label, "approvedAt": record.approved_at }))
        .collect();
    // Grants are stored only when on; the owner's list always spells them out.
    let devices: Vec<Value> = list_devices(&store)
        .into_iter()
        .map(|device| {
            let mut value = serde_json::to_value(&device).unwrap_or(Value::Null);
            if let Some(map) = value.as_object_mut() {
                map.insert("desktopView".into(), device.desktop_view.into());
                map.insert("desktopStop".into(), device.desktop_stop.into());
                map.insert("displays".into(), device.displays.into());
            }
            value
        })
        .collect();
    json_no_store(StatusCode::OK, &json!({ "devices": devices, "posters": posters }))
}

/// `{ action: "approve", userCode, scope }` or `{ action: "revoke", id }`
/// (owner session + CSRF header, or NIP-98).
pub async fn post_devices(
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
    let body = match json_body(&body) {
        Ok(body) => body,
        Err(message) => return fail(400, message),
    };
    let file = state.config.auth_store_path();
    let now = now_ms();
    match body.get("action").and_then(Value::as_str) {
        Some("approve") => {
            let Some(scope) = body.get("scope").and_then(Value::as_str).and_then(DeviceScope::parse) else {
                return fail(400, "scope must be view or triage");
            };
            let code = match normalize_user_code(&js_string(body.get("userCode"))) {
                Ok(code) => code,
                Err(error) => return fail(400, error),
            };
            let grants = match grants_from(&body) {
                Ok(grants) => grants,
                Err(message) => return fail(400, message),
            };
            match approve_pairing(&code, scope, grants, &file, now).await {
                Ok(label) => json_no_store(StatusCode::OK, &json!({ "approved": true, "label": label })),
                Err(error) => fail(400, error),
            }
        }
        Some("set-desktop") => {
            let id = js_string(body.get("id"));
            let valid = id.len() == 36 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'));
            if !valid {
                return fail(400, "id must be a device id");
            }
            let grants = match grants_from(&body) {
                Ok(grants) => grants,
                Err(message) => return fail(400, message),
            };
            match set_desktop_grants(&id, grants, &file, now).await {
                Ok(true) => json_no_store(StatusCode::OK, &json!({ "updated": true })),
                Ok(false) => fail(404, "no such device"),
                Err(error) => fail(400, error),
            }
        }
        Some("set-displays") => {
            let id = js_string(body.get("id"));
            let valid = id.len() == 36 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'));
            if !valid {
                return fail(400, "id must be a device id");
            }
            let Some(allowed) = body.get("displays").and_then(Value::as_bool) else {
                return fail(400, "displays must be true or false");
            };
            match set_display_grant(&id, allowed, &file, now).await {
                Ok(true) => json_no_store(StatusCode::OK, &json!({ "updated": true })),
                Ok(false) => fail(404, "no such device"),
                Err(error) => fail(400, error),
            }
        }
        Some("revoke") => {
            let id = js_string(body.get("id"));
            let valid = id.len() == 36 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'));
            if !valid {
                return fail(400, "id must be a device id");
            }
            match revoke_device(&id, &file, now).await {
                Ok(revoked) => {
                    // Sending checks pairing again, so a failure here only delays the cleanup.
                    if let Err(error) = crate::push::forget_unpaired(&state).await {
                        tracing::warn!(%error, "could not forget a revoked device's push registration");
                    }
                    json_no_store(StatusCode::OK, &json!({ "revoked": revoked }))
                }
                Err(error) => fail(400, error),
            }
        }
        Some("approve-poster") => {
            let pubkey = js_string(body.get("pubkey")).to_lowercase();
            if !crate::hex_id::is_hex64(&pubkey) || pubkey == state.config.owner_pubkey {
                return fail(400, "pubkey must be a 64-hex key other than the owner's");
            }
            let label: String = js_string(body.get("label")).trim().chars().take(60).collect();
            let label = if label.is_empty() { format!("{} (TV)", state.config.owner_label) } else { label };
            let record = AliasRecord { label, approved_at: crate::jstime::iso_ms(now) };
            let key = pubkey.clone();
            let result = mutate_auth(&file, now, move |mut current| {
                current.owner_aliases.insert(key, record);
                Ok((current, ()))
            })
            .await;
            match result {
                Ok(()) => match refresh_owner_aliases(&state).await {
                    Ok(()) => json_no_store(StatusCode::OK, &json!({ "approved": true })),
                    Err(error) => fail(500, error),
                },
                Err(error) => fail(400, error),
            }
        }
        Some("revoke-poster") => {
            let pubkey = js_string(body.get("pubkey")).to_lowercase();
            if !crate::hex_id::is_hex64(&pubkey) {
                return fail(400, "pubkey must be 64 hex characters");
            }
            let result = mutate_auth(&file, now, move |mut current| {
                let removed = current.owner_aliases.remove(&pubkey).is_some();
                Ok((current, removed))
            })
            .await;
            match result {
                Ok(revoked) => match refresh_owner_aliases(&state).await {
                    Ok(()) => json_no_store(StatusCode::OK, &json!({ "revoked": revoked })),
                    Err(error) => fail(500, error),
                },
                Err(error) => fail(400, error),
            }
        }
        _ => fail(400, "unknown action"),
    }
}

/// Is this device signed in, and does triage require it yet?
pub async fn get_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => json_no_store(
            StatusCode::OK,
            &json!({
                "signedIn": session_valid(&store, read_cookie(&headers).as_deref(), now_ms()),
                "requireSession": store.require_session,
            }),
        ),
        Err(error) => fail(500, error),
    }
}

/// Sign in with a NIP-98 event signed by the owner key (`{ event }`).
pub async fn post_session(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !same_origin_write(&headers) {
        return fail(403, "cross-site sign-in refused");
    }
    let body = match json_body(&body) {
        Ok(body) => body,
        Err(message) => return fail(400, message),
    };
    let null = Value::Null;
    let label = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let now = now_ms();
    let created = create_session(
        body.get("event").unwrap_or(&null),
        label,
        &state.config.owner_pubkey,
        &state.config.public_origins,
        &state.config.auth_store_path(),
        now,
    )
    .await;
    match created {
        Ok((token, expires_at)) => with_cookie(
            json_no_store(StatusCode::OK, &json!({ "signedIn": true, "expiresAt": expires_at })),
            &session_cookie(&token, &expires_at, now),
        ),
        Err(error) => fail(401, error),
    }
}

/// Turn "require sign-in for every triage change" on or off
/// (`{ requireSession }`).
pub async fn put_session(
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
    let value = match json_body(&body) {
        Ok(value) => value,
        Err(message) => return fail(400, message),
    };
    let Some(require) = value.get("requireSession").and_then(Value::as_bool) else {
        return fail(400, "requireSession must be true or false");
    };
    match set_require_session(require, &state.config.auth_store_path(), now_ms()).await {
        Ok(()) => json_no_store(StatusCode::OK, &json!({ "signedIn": true, "requireSession": require })),
        Err(error) => fail(400, error),
    }
}

/// Sign this device out.
pub async fn delete_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !same_origin_write(&headers) {
        return fail(403, "cross-site sign-out refused");
    }
    match end_session(read_cookie(&headers).as_deref(), &state.config.auth_store_path(), now_ms()).await {
        Ok(()) => with_cookie(json_no_store(StatusCode::OK, &json!({ "signedIn": false })), &cleared_session_cookie()),
        Err(error) => fail(500, error).into_response(),
    }
}
