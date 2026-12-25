//! Request authentication for the routes: the cookie / device / bearer rules
//! of `authorizeOwnerWrite`, plus per-request NIP-98 owner authentication.
//!
//! A valid `Authorization: Nostr` header counts as the owner for that request
//! only, so `x-buzz-triage` is not required with it (it is not an ambient
//! credential: a browser never attaches it on its own). A device or bearer
//! credential in the same request is refused.

use axum::http::{HeaderMap, Method, Uri};

use crate::auth::gate::{
    authorization_values, authorize_desktop_read, authorize_desktop_stop, authorize_display_use, authorize_owner_write,
    device_for, device_mixed_with_other_credentials, has_bearer, has_device_scheme, has_nostr_scheme,
    read_device_token, WriteAuth, WriteNeed,
};
use crate::auth::nip98::{
    consume_nip98_event, decode_nostr_header, verify_caller_request, verify_request_event, RequestFacts,
};
use crate::auth::session::{read_cookie, same_origin_write, session_valid};
use crate::auth::store::read_auth_store;
use crate::jstime::now_ms;
use crate::state::AppState;

/// The parts of a request the guards look at.
pub struct Req<'a> {
    /// Headers.
    pub headers: &'a HeaderMap,
    /// Method.
    pub method: &'a Method,
    /// URI as received (path and query).
    pub uri: &'a Uri,
    /// Raw body bytes.
    pub body: &'a [u8],
}

const DEVICE_REFUSAL: &str = "do this from your phone or desktop";
const BEARER_REFUSAL: &str = "proposal credentials cannot change triage state";

async fn nip98_owner(state: &AppState, req: &Req<'_>, now: i64) -> WriteAuth {
    if has_bearer(req.headers) {
        return WriteAuth::refuse(403, BEARER_REFUSAL);
    }
    if has_device_scheme(req.headers) {
        return WriteAuth::refuse(403, DEVICE_REFUSAL);
    }
    let nostr: Vec<String> = authorization_values(req.headers)
        .into_iter()
        .filter(|value| value.len() >= 6 && value.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("nostr ")))
        .collect();
    let [header] = nostr.as_slice() else {
        return WriteAuth::refuse(401, "exactly one Nostr authorization is allowed");
    };
    let path_and_query = req.uri.path_and_query().map_or("/", |p| p.as_str());
    let facts = RequestFacts { method: req.method.as_str(), path_and_query, body: req.body };
    let verified = decode_nostr_header(header).and_then(|raw| {
        verify_request_event(&raw, &state.config.owner_pubkey, &state.config.public_origins, &facts, now)
    });
    let event = match verified {
        Ok(event) => event,
        Err(error) => return WriteAuth::refuse(401, error.0),
    };
    match consume_nip98_event(&event.id, event.created_at, &state.config.auth_store_path(), now).await {
        Ok(()) => WriteAuth::Ok { owner: true, device: None },
        Err(error) => WriteAuth::refuse(401, error.0),
    }
}

/// Gate for writes: the buzz-ui rules, or a valid NIP-98 owner signature.
pub async fn authorize_write(state: &AppState, req: &Req<'_>, need: WriteNeed<'_>) -> WriteAuth {
    let now = now_ms();
    if has_nostr_scheme(req.headers) {
        return nip98_owner(state, req, now).await;
    }
    match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => authorize_owner_write(req.headers, &store, need, now),
        Err(error) => WriteAuth::refuse(500, error.0),
    }
}

/// Gate for owner reads (`GET /api/auth/devices`): the signed-in session, or
/// a valid NIP-98 owner signature. Bearer and device credentials are refused
/// outright rather than ignored, so they can never ride along with an owner
/// credential.
pub async fn authorize_owner_read(state: &AppState, req: &Req<'_>) -> WriteAuth {
    let now = now_ms();
    if has_nostr_scheme(req.headers) {
        return nip98_owner(state, req, now).await;
    }
    if has_bearer(req.headers) {
        return WriteAuth::refuse(403, BEARER_REFUSAL);
    }
    if has_device_scheme(req.headers) {
        return WriteAuth::refuse(403, DEVICE_REFUSAL);
    }
    match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) if session_valid(&store, read_cookie(req.headers).as_deref(), now) => {
            WriteAuth::Ok { owner: true, device: None }
        }
        Ok(_) => WriteAuth::refuse(401, "sign in to do this"),
        Err(error) => WriteAuth::refuse(500, error.0),
    }
}

/// Gate for thread media (`GET /api/triage/media`): any paired device (view
/// or triage scope), the signed-in owner session, or a NIP-98 owner
/// signature. Bearer credentials are refused.
pub async fn authorize_media_read(state: &AppState, req: &Req<'_>) -> WriteAuth {
    let now = now_ms();
    if has_nostr_scheme(req.headers) {
        return nip98_owner(state, req, now).await;
    }
    if has_bearer(req.headers) {
        return WriteAuth::refuse(403, BEARER_REFUSAL);
    }
    let store = match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => store,
        Err(error) => return WriteAuth::refuse(500, error.0),
    };
    if has_device_scheme(req.headers) {
        if device_mixed_with_other_credentials(req.headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        return match device_for(&store, read_device_token(req.headers).as_deref()) {
            Some(device) => WriteAuth::Ok { owner: false, device: Some(device) },
            None => WriteAuth::refuse(401, "this device is not paired (or was revoked)"),
        };
    }
    if session_valid(&store, read_cookie(req.headers).as_deref(), now) {
        return WriteAuth::Ok { owner: true, device: None };
    }
    WriteAuth::refuse(401, "pair this device or sign in to see images")
}

/// Gate for push registration/test writes: same principals as
/// [`authorize_media_read`], plus the CSRF header and same-origin check when
/// authenticating with a browser session cookie (native Device / Nostr callers
/// are not ambient browser credentials).
pub async fn authorize_media_write(state: &AppState, req: &Req<'_>) -> WriteAuth {
    let auth = authorize_media_read(state, req).await;
    if matches!(auth, WriteAuth::Ok { owner: true, device: None })
        && !has_nostr_scheme(req.headers)
        && !same_origin_write(req.headers)
    {
        return WriteAuth::refuse(403, "cross-site push write refused");
    }
    auth
}

async fn desktop_gate(
    state: &AppState,
    req: &Req<'_>,
    gate: fn(&HeaderMap, &crate::auth::store::AuthStore, i64) -> WriteAuth,
) -> WriteAuth {
    let now = now_ms();
    if has_nostr_scheme(req.headers) {
        return nip98_owner(state, req, now).await;
    }
    match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => gate(req.headers, &store, now),
        Err(error) => WriteAuth::refuse(500, error.0),
    }
}

/// Gate for the desktop view: owner session, NIP-98 owner, or a device with
/// the explicit `desktop_view` grant. Checked before SSH or the frame cache.
pub async fn authorize_desktop_view(state: &AppState, req: &Req<'_>) -> WriteAuth {
    desktop_gate(state, req, authorize_desktop_read).await
}

/// Gate for desktop Stop: always authenticated (even with `require_session`
/// off): owner session + CSRF, NIP-98 owner, or a device with `desktop_stop`.
pub async fn authorize_desktop_stop_request(state: &AppState, req: &Req<'_>) -> WriteAuth {
    desktop_gate(state, req, authorize_desktop_stop).await
}

/// Gate for using displays: owner session, NIP-98 owner, or a triage device
/// with the `displays` grant. Reads count too: they say what is on each TV.
pub async fn authorize_displays(state: &AppState, req: &Req<'_>) -> WriteAuth {
    let gate: fn(&HeaderMap, &crate::auth::store::AuthStore, i64) -> WriteAuth = if req.method == Method::GET {
        |headers, store, now| authorize_display_use(headers, store, false, now)
    } else {
        |headers, store, now| authorize_display_use(headers, store, true, now)
    };
    desktop_gate(state, req, gate).await
}

/// A NIP-98 signature from any pubkey, consumed so it cannot be replayed.
///
/// Not the owner gate: thread titles are read by the agent that signed, and
/// channel access is checked afterwards. A missing, mixed, or bad signature
/// is a 401 with the same message an unsigned request gets, except two Nostr
/// headers, which are refused as ambiguous.
pub async fn authorize_nip98_caller(state: &AppState, req: &Req<'_>) -> Result<String, (u16, String)> {
    let unsigned = (401, "sign this request (Authorization: Nostr)".to_string());
    if has_bearer(req.headers) || has_device_scheme(req.headers) || !has_nostr_scheme(req.headers) {
        return Err(unsigned);
    }
    let nostr: Vec<String> = authorization_values(req.headers)
        .into_iter()
        .filter(|value| value.len() >= 6 && value.get(..6).is_some_and(|scheme| scheme.eq_ignore_ascii_case("nostr ")))
        .collect();
    let [header] = nostr.as_slice() else {
        return Err((401, "exactly one Nostr authorization is allowed".to_string()));
    };
    let now = now_ms();
    let path_and_query = req.uri.path_and_query().map_or("/", |path| path.as_str());
    let facts = RequestFacts { method: req.method.as_str(), path_and_query, body: req.body };
    let event = match decode_nostr_header(header)
        .and_then(|raw| verify_caller_request(&raw, &state.config.public_origins, &facts, now))
    {
        Ok(event) => event,
        Err(error) => return Err((401, error.0)),
    };
    match consume_nip98_event(&event.id, event.created_at, &state.config.auth_store_path(), now).await {
        Ok(()) => Ok(event.pubkey),
        Err(error) => Err((401, error.0)),
    }
}

/// Any credential this server recognises, for `HIVE_REQUIRE_AUTH`: a valid
/// NIP-98 owner signature (checked, not consumed: the route's own guard
/// consumes it where it needs replay protection), the owner session, or any
/// paired device. Bearer (proposal) credentials and anonymous requests fail.
pub async fn authorize_any_reader(state: &AppState, req: &Req<'_>) -> WriteAuth {
    let now = now_ms();
    if has_bearer(req.headers) {
        return WriteAuth::refuse(403, BEARER_REFUSAL);
    }
    if has_nostr_scheme(req.headers) {
        if has_device_scheme(req.headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        let nostr: Vec<String> = authorization_values(req.headers)
            .into_iter()
            .filter(|value| value.len() >= 6 && value.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("nostr ")))
            .collect();
        let [header] = nostr.as_slice() else {
            return WriteAuth::refuse(401, "exactly one Nostr authorization is allowed");
        };
        let path_and_query = req.uri.path_and_query().map_or("/", |p| p.as_str());
        let facts = RequestFacts { method: req.method.as_str(), path_and_query, body: req.body };
        let verified = decode_nostr_header(header).and_then(|raw| {
            verify_request_event(&raw, &state.config.owner_pubkey, &state.config.public_origins, &facts, now)
        });
        return match verified {
            Ok(_) => WriteAuth::Ok { owner: true, device: None },
            Err(error) => WriteAuth::refuse(401, error.0),
        };
    }
    let store = match read_auth_store(&state.config.auth_store_path()).await {
        Ok(store) => store,
        Err(error) => return WriteAuth::refuse(500, error.0),
    };
    if has_device_scheme(req.headers) {
        if device_mixed_with_other_credentials(req.headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        return match device_for(&store, read_device_token(req.headers).as_deref()) {
            Some(device) => WriteAuth::Ok { owner: false, device: Some(device) },
            None => WriteAuth::refuse(401, "this device is not paired (or was revoked)"),
        };
    }
    if session_valid(&store, read_cookie(req.headers).as_deref(), now) {
        return WriteAuth::Ok { owner: true, device: None };
    }
    WriteAuth::refuse(401, "sign in or pair this device")
}
