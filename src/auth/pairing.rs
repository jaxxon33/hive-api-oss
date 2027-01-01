//! Device pairing (OAuth device-flow style): the TV starts a pairing, the
//! owner approves its user code, the device's next poll collects its token
//! exactly once.

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use uuid::Uuid;

use super::store::{
    mutate_auth, random_bytes, sha256_hex, Approval, AuthStore, DeviceRecord, DeviceScope, PairingRecord,
};
use crate::error::{Error, Res};
use crate::jstime::{iso_ms, parse_ms};

/// Header scheme for paired devices.
pub const DEVICE_AUTH_SCHEME: &str = "Device";
const PAIRING_MINUTES: i64 = 10;
const MAX_PAIRINGS: usize = 5;
const MAX_DEVICES: usize = 20;
/// No 0/O/1/I/L: the code is read off a TV across a room.
const USER_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// `POST /api/auth/device` `start` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingStart {
    /// Code shown on the device.
    pub user_code: String,
    /// Secret the device polls with.
    pub device_code: String,
    /// Expiry.
    pub expires_at: String,
}

/// `POST /api/auth/device` `poll` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum PollResult {
    /// Not approved yet.
    #[serde(rename_all = "camelCase")]
    Pending {
        /// Expiry.
        expires_at: String,
    },
    /// Unknown or expired (also: the token was already collected).
    Expired,
    /// Approved: the device's token, handed out once.
    Approved {
        /// Device token.
        token: String,
        /// Granted scope.
        scope: DeviceScope,
        /// Label.
        label: String,
    },
}

/// The owner-facing description of a pending pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPairing {
    /// Label.
    pub label: String,
    /// Expiry.
    pub expires_at: String,
}

/// Normalize a typed code: dashes, spaces and case don't matter.
pub fn normalize_user_code(raw: &str) -> Res<String> {
    let code: String = raw.to_uppercase().chars().filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit()).collect();
    let valid = code.len() == 8 && code.bytes().all(|c| USER_CODE_ALPHABET.contains(&c));
    if !valid {
        return Err(Error::new("pairing code must be 8 characters"));
    }
    Ok(code)
}

pub(crate) fn new_user_code() -> String {
    random_bytes::<8>()
        .iter()
        .map(|byte| char::from(USER_CODE_ALPHABET[usize::from(*byte) % USER_CODE_ALPHABET.len()]))
        .collect()
}

pub(crate) fn clean_label(raw: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N} ()'._-]").ok());
    let stripped = match re {
        Some(re) => re.replace_all(raw, "").into_owned(),
        None => raw.to_string(),
    };
    let label: String = stripped.trim().chars().take(60).collect();
    if label.is_empty() {
        "Device".to_string()
    } else {
        label
    }
}

/// A device asks to pair. It keeps `deviceCode` secret and shows `userCode`.
pub async fn start_pairing(label: &str, file: &Path, now: i64) -> Res<PairingStart> {
    let label = clean_label(label);
    mutate_auth(file, now, move |mut current| {
        current.pairings.retain(|_, record| parse_ms(&record.expires_at).is_some_and(|at| at > now));
        if current.pairings.len() >= MAX_PAIRINGS {
            return Err(Error::new("too many pairings in progress; try again in a few minutes"));
        }
        let device_code = hex::encode(random_bytes::<32>());
        let user_code = new_user_code();
        let expires_at = iso_ms(now + PAIRING_MINUTES * 60_000);
        current.pairings.insert(
            sha256_hex(&device_code),
            PairingRecord { user_code: user_code.clone(), label, expires_at: expires_at.clone(), approved: None },
        );
        Ok((current, PairingStart { user_code, device_code, expires_at }))
    })
    .await
}

/// The pending pairing for a user code, for the owner's confirmation screen.
pub fn pending_pairing(store: &AuthStore, user_code: &str, now: i64) -> Option<PendingPairing> {
    store
        .pairings
        .values()
        .find(|record| {
            record.user_code == user_code
                && parse_ms(&record.expires_at).is_some_and(|at| at > now)
                && record.approved.is_none()
        })
        .map(|record| PendingPairing { label: record.label.clone(), expires_at: record.expires_at.clone() })
}

/// The owner approves a user code (the caller has checked their credential).
/// Returns the pairing's label.
pub async fn approve_pairing(
    user_code: &str,
    scope: DeviceScope,
    grants: DesktopGrants,
    file: &Path,
    now: i64,
) -> Res<String> {
    grants.check(scope)?;
    let user_code = user_code.to_string();
    mutate_auth(file, now, move |mut current| {
        let hash = current
            .pairings
            .iter()
            .find(|(_, record)| record.user_code == user_code && record.approved.is_none())
            .map(|(hash, _)| hash.clone())
            .ok_or_else(|| Error::new("no pending pairing with that code (it may have expired)"))?;
        if current.devices.len() >= MAX_DEVICES {
            return Err(Error::new(format!("at most {MAX_DEVICES} paired devices")));
        }
        let label = match current.pairings.get_mut(&hash) {
            Some(record) => {
                record.approved = Some(Approval {
                    scope,
                    id: Uuid::new_v4().to_string(),
                    desktop_view: grants.view,
                    desktop_stop: grants.stop,
                });
                record.label.clone()
            }
            None => String::new(),
        };
        Ok((current, label))
    })
    .await
}

/// The device polls with its secret code; an approved pairing yields its token
/// exactly once.
pub async fn poll_pairing(device_code: &str, file: &Path, now: i64) -> Res<PollResult> {
    let device_code = device_code.to_lowercase();
    let valid = device_code.len() == 64 && device_code.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(Error::new("deviceCode must be 64 hex"));
    }
    let key = sha256_hex(&device_code);
    mutate_auth(file, now, move |mut current| {
        let Some(record) = current.pairings.get(&key).cloned() else {
            return Ok((current, PollResult::Expired));
        };
        let Some(approved) = record.approved else {
            return Ok((current, PollResult::Pending { expires_at: record.expires_at }));
        };
        let token = hex::encode(random_bytes::<32>());
        current.pairings.remove(&key);
        current.devices.insert(
            sha256_hex(&token),
            DeviceRecord {
                id: approved.id,
                label: record.label.clone(),
                scope: approved.scope,
                created_at: iso_ms(now),
                desktop_view: approved.desktop_view,
                desktop_stop: approved.desktop_stop,
                displays: false,
            },
        );
        Ok((current, PollResult::Approved { token, scope: approved.scope, label: record.label }))
    })
    .await
}

/// Paired devices, oldest first.
pub fn list_devices(store: &AuthStore) -> Vec<DeviceRecord> {
    let mut devices: Vec<DeviceRecord> = store.devices.values().cloned().collect();
    devices.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    devices
}

/// The owner's desktop grants for a device. Both default to off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DesktopGrants {
    /// May see the desktop.
    pub view: bool,
    /// May press Stop.
    pub stop: bool,
}

impl DesktopGrants {
    /// Stop is a triage-scope control; a view-only device never gets it.
    pub fn check(self, scope: DeviceScope) -> Res<()> {
        if self.stop && scope != DeviceScope::Triage {
            return Err(Error::new("desktopStop needs a triage-scope device"));
        }
        Ok(())
    }
}

/// Change a paired device's desktop grants (owner only; the caller checked).
/// Returns false when no such device exists.
pub async fn set_desktop_grants(id: &str, grants: DesktopGrants, file: &Path, now: i64) -> Res<bool> {
    let id = id.to_string();
    mutate_auth(file, now, move |mut current| {
        let mut found = false;
        for record in current.devices.values_mut().filter(|record| record.id == id) {
            grants.check(record.scope)?;
            record.desktop_view = grants.view;
            record.desktop_stop = grants.stop;
            found = true;
        }
        Ok((current, found))
    })
    .await
}

/// Let a paired device use displays, or stop it (owner only; the caller
/// checked). Returns false when no such device exists.
pub async fn set_display_grant(id: &str, allowed: bool, file: &Path, now: i64) -> Res<bool> {
    let id = id.to_string();
    mutate_auth(file, now, move |mut current| {
        let mut found = false;
        for record in current.devices.values_mut().filter(|record| record.id == id) {
            if allowed && record.scope != DeviceScope::Triage {
                return Err(Error::new("displays needs a triage-scope device"));
            }
            record.displays = allowed;
            found = true;
        }
        Ok((current, found))
    })
    .await
}

/// Revoke a device by id; true when one was removed.
pub async fn revoke_device(id: &str, file: &Path, now: i64) -> Res<bool> {
    let id = id.to_string();
    mutate_auth(file, now, move |mut current| {
        let before = current.devices.len();
        current.devices.retain(|_, record| record.id != id);
        let removed = current.devices.len() != before;
        Ok((current, removed))
    })
    .await
}
