//! Authorization for triage writes and owner-only operations
//! (`authorizeOwnerWrite` in buzz-ui, extended with per-request NIP-98).

use axum::http::{header::AUTHORIZATION, HeaderMap};

use super::session::{read_cookie, same_origin_write, session_valid};
use super::store::{sha256_hex, AuthStore, DeviceRecord, DeviceScope};

/// What a triage-scoped device may do: exactly the controls the owner approves
/// on the pairing screen ("View + settle/snooze"), plus undoing those within
/// a minute. Anything else is refused.
pub const DEVICE_TRIAGE_ACTIONS: [&str; 4] = ["settle", "snooze", "wake", "undo"];

/// `Owner`: the owner only. `Action`: an ordinary triage write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteNeed<'a> {
    /// Owner credential always required.
    Owner,
    /// Ordinary action (needs the owner only once "require sign-in" is on).
    Action(&'a str),
}

/// Outcome of an authorization check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAuth {
    /// Allowed.
    Ok {
        /// The caller is the owner.
        owner: bool,
        /// The paired device, when a device token authorized the call.
        device: Option<DeviceRecord>,
    },
    /// Refused.
    Err {
        /// HTTP status.
        status: u16,
        /// Message.
        error: String,
    },
}

impl WriteAuth {
    /// Build a refusal.
    pub fn refuse(status: u16, error: impl Into<String>) -> Self {
        Self::Err { status, error: error.into() }
    }

    /// True when allowed.
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }
}

/// Every `Authorization` header value, in order.
pub fn authorization_values(headers: &HeaderMap) -> Vec<String> {
    headers.get_all(AUTHORIZATION).iter().map(|v| v.to_str().unwrap_or("\u{0}invalid").to_string()).collect()
}

fn scheme_is(value: &str, scheme: &str) -> bool {
    value.len() > scheme.len()
        && value.is_char_boundary(scheme.len())
        && value[..scheme.len()].eq_ignore_ascii_case(scheme)
        && value[scheme.len()..].starts_with(|c: char| c.is_whitespace())
}

/// True when any `Authorization` header is a bearer credential.
pub fn has_bearer(headers: &HeaderMap) -> bool {
    authorization_values(headers).iter().any(|value| scheme_is(value, "bearer"))
}

/// True when any `Authorization` header uses the `Device` scheme.
pub fn has_device_scheme(headers: &HeaderMap) -> bool {
    authorization_values(headers).iter().any(|value| scheme_is(value, "device"))
}

/// True when any `Authorization` header uses the `Nostr` scheme.
pub fn has_nostr_scheme(headers: &HeaderMap) -> bool {
    authorization_values(headers).iter().any(|value| scheme_is(value, "nostr"))
}

/// `Authorization: Device <64 hex>` from a paired device, if well-formed.
pub fn read_device_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    if !scheme_is(value, "device") {
        return None;
    }
    let token = value[6..].trim_start();
    let ok = token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then(|| token.to_lowercase())
}

/// `Authorization: Display <64 hex>` from a TV showing `/tv`, if well-formed.
/// It is good for the display's own calls only, never for anything else.
pub fn read_display_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    if !scheme_is(value, "display") {
        return None;
    }
    let token = value[7..].trim_start();
    let ok = token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then(|| token.to_lowercase())
}

/// The bearer token (64 hex) from the `Authorization` header, if well-formed.
pub fn read_bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    if !scheme_is(value, "bearer") {
        return None;
    }
    let token = value[6..].trim_start();
    let ok = token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then(|| token.to_lowercase())
}

/// The paired device behind a token, if any.
pub fn device_for(store: &AuthStore, token: Option<&str>) -> Option<DeviceRecord> {
    token.and_then(|t| store.devices.get(&sha256_hex(t)).cloned())
}

/// Gate for the owner's writes using the cookie / device paths (no NIP-98).
/// Proposal (bearer) credentials never pass. Owner-only needs (accepting
/// suggestions, the require-sign-in switch, device management) always need the
/// session; ordinary actions need it once the owner turned it on. Paired
/// devices may only do [`DEVICE_TRIAGE_ACTIONS`].
pub fn authorize_owner_write(headers: &HeaderMap, store: &AuthStore, need: WriteNeed<'_>, now: i64) -> WriteAuth {
    if has_bearer(headers) {
        return WriteAuth::refuse(403, "proposal credentials cannot change triage state");
    }
    // Every browser write sends the header, signed in or not.
    if !same_origin_write(headers) {
        return WriteAuth::refuse(403, "cross-site triage write refused");
    }
    if has_device_scheme(headers) {
        if device_mixed_with_other_credentials(headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        // A paired device acts only within its scope, and never for
        // owner-only actions.
        let Some(device) = device_for(store, read_device_token(headers).as_deref()) else {
            return WriteAuth::refuse(401, "this device is not paired (or was revoked)");
        };
        if device.scope != DeviceScope::Triage {
            return WriteAuth::refuse(403, "this device is view-only");
        }
        let allowed = match need {
            WriteNeed::Owner => false,
            WriteNeed::Action(action) => DEVICE_TRIAGE_ACTIONS.contains(&action),
        };
        if !allowed {
            return WriteAuth::refuse(403, "do this from your phone or desktop");
        }
        return WriteAuth::Ok { owner: false, device: Some(device) };
    }
    let owner = session_valid(store, read_cookie(headers).as_deref(), now);
    if (need == WriteNeed::Owner || store.require_session) && !owner {
        return WriteAuth::refuse(401, "sign in to do this");
    }
    WriteAuth::Ok { owner, device: None }
}

const BEARER_REFUSAL: &str = "proposal credentials cannot reach the desktop";

/// True when a device credential shares the request with another
/// `Authorization` header (a Device token is the only credential allowed).
pub fn device_mixed_with_other_credentials(headers: &HeaderMap) -> bool {
    has_device_scheme(headers) && authorization_values(headers).len() > 1
}

/// Gate for the desktop view (`GET /api/desktop`, `/api/desktop/frame`): the
/// signed-in owner session, or a paired device the owner explicitly granted
/// `desktop_view`. Never anonymous, whatever `require_session` says; bearer
/// credentials, unknown/revoked devices and credential mixes are refused.
/// (NIP-98 owner requests are handled by the caller.)
pub fn authorize_desktop_read(headers: &HeaderMap, store: &AuthStore, now: i64) -> WriteAuth {
    if has_bearer(headers) {
        return WriteAuth::refuse(403, BEARER_REFUSAL);
    }
    if has_device_scheme(headers) {
        if device_mixed_with_other_credentials(headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        let Some(device) = device_for(store, read_device_token(headers).as_deref()) else {
            return WriteAuth::refuse(401, "this device is not paired (or was revoked)");
        };
        if !device.desktop_view {
            return WriteAuth::refuse(403, "this device may not see the desktop");
        }
        return WriteAuth::Ok { owner: false, device: Some(device) };
    }
    if session_valid(store, read_cookie(headers).as_deref(), now) {
        return WriteAuth::Ok { owner: true, device: None };
    }
    WriteAuth::refuse(401, "sign in or pair this device to see the desktop")
}

/// Gate for `POST /api/desktop/stop`: the signed-in owner (cookie + CSRF
/// header), or a triage-scope device the owner granted `desktop_stop`. Unlike
/// triage actions this is authenticated even with `require_session` off, and
/// a device is never trusted for anything else. (NIP-98 is the caller's.)
pub fn authorize_desktop_stop(headers: &HeaderMap, store: &AuthStore, now: i64) -> WriteAuth {
    if has_bearer(headers) {
        return WriteAuth::refuse(403, BEARER_REFUSAL);
    }
    if !same_origin_write(headers) {
        return WriteAuth::refuse(403, "cross-site desktop write refused");
    }
    if has_device_scheme(headers) {
        if device_mixed_with_other_credentials(headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        let Some(device) = device_for(store, read_device_token(headers).as_deref()) else {
            return WriteAuth::refuse(401, "this device is not paired (or was revoked)");
        };
        if device.scope != DeviceScope::Triage {
            return WriteAuth::refuse(403, "this device is view-only");
        }
        if !device.desktop_stop {
            return WriteAuth::refuse(403, "this device may not stop the desktop");
        }
        return WriteAuth::Ok { owner: false, device: Some(device) };
    }
    if session_valid(store, read_cookie(headers).as_deref(), now) {
        return WriteAuth::Ok { owner: true, device: None };
    }
    WriteAuth::refuse(401, "sign in to stop the desktop")
}

/// Gate for using displays (list, show, stop, off): the signed-in owner
/// (cookie, plus the CSRF header on writes), or a triage-scope device the owner
/// granted `displays`. Always authenticated: the list says what is on each TV.
/// (NIP-98 is the caller's.)
pub fn authorize_display_use(headers: &HeaderMap, store: &AuthStore, write: bool, now: i64) -> WriteAuth {
    if has_bearer(headers) {
        return WriteAuth::refuse(403, "proposal credentials cannot use displays");
    }
    if write && !same_origin_write(headers) {
        return WriteAuth::refuse(403, "cross-site display write refused");
    }
    if has_device_scheme(headers) {
        if device_mixed_with_other_credentials(headers) {
            return WriteAuth::refuse(403, "send exactly one credential");
        }
        let Some(device) = device_for(store, read_device_token(headers).as_deref()) else {
            return WriteAuth::refuse(401, "this device is not paired (or was revoked)");
        };
        if device.scope != DeviceScope::Triage {
            return WriteAuth::refuse(403, "this device is view-only");
        }
        if !device.displays {
            return WriteAuth::refuse(403, "this device may not use TVs yet");
        }
        return WriteAuth::Ok { owner: false, device: Some(device) };
    }
    if session_valid(store, read_cookie(headers).as_deref(), now) {
        return WriteAuth::Ok { owner: true, device: None };
    }
    WriteAuth::refuse(401, "sign in or pair this device to use TVs")
}
