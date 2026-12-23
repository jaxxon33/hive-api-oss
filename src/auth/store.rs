//! The auth store (`triage-auth.json`): sessions, paired devices, pairings in
//! progress and the replay guards. Same file format as buzz-ui, plus the
//! `usedNip98` replay cache that only hive-api writes.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Res};
use crate::hex_id::is_hex64;
use crate::jstime::parse_ms;
use crate::state_file::{lock_for, read_json, write_json_atomic};

// Grants are written only when on, so records stay byte-identical to buzz-ui's.
fn is_false(value: &bool) -> bool {
    !*value
}

/// What a paired device may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceScope {
    /// Read only.
    View,
    /// Read plus settle/snooze/wake.
    Triage,
}

impl DeviceScope {
    /// Parse `view` or `triage`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "view" => Some(Self::View),
            "triage" => Some(Self::Triage),
            _ => None,
        }
    }
}

/// A signed-in browser/app session (keyed by sha256 of its token).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    /// Creation time.
    pub created_at: String,
    /// Expiry.
    pub expires_at: String,
    /// User agent label.
    pub label: String,
}

/// A paired device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecord {
    /// Device id (uuid).
    pub id: String,
    /// Label.
    pub label: String,
    /// Scope.
    pub scope: DeviceScope,
    /// When it collected its token.
    pub created_at: String,
    /// Owner-granted: may see the agent desktop (the whole screen). Default off.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop_view: bool,
    /// Owner-granted: may press Stop on the agent desktop. Default off; only
    /// honoured for triage-scope devices.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop_stop: bool,
    /// Owner-granted: may show things on displays and turn them off. Default
    /// off; only honoured for triage-scope devices.
    #[serde(default, skip_serializing_if = "is_false")]
    pub displays: bool,
}

/// An approval waiting to be collected by the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    /// Granted scope.
    pub scope: DeviceScope,
    /// New device id.
    pub id: String,
    /// Desktop grants the owner chose at approval (default off).
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop_view: bool,
    /// See [`DeviceRecord::desktop_stop`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop_stop: bool,
}

/// A pairing in progress (OAuth device-flow style).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingRecord {
    /// Code shown on the device.
    pub user_code: String,
    /// Label.
    pub label: String,
    /// Expiry.
    pub expires_at: String,
    /// Set when the owner approved.
    pub approved: Option<Approval>,
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AuthStore {
    /// sha256(token) → session. Tokens themselves are never stored.
    pub sessions: BTreeMap<String, SessionRecord>,
    /// Once on, every triage write needs the owner.
    pub require_session: bool,
    /// Used sign-in event ids → expiry.
    pub used_logins: BTreeMap<String, String>,
    /// sha256(device token) → device.
    pub devices: BTreeMap<String, DeviceRecord>,
    /// sha256(device code) → pairing in progress.
    pub pairings: BTreeMap<String, PairingRecord>,
    /// Used per-request NIP-98 event ids → expiry (hive-api only).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub used_nip98: BTreeMap<String, String>,
    /// Owner-approved posting keys (e.g. an Apple TV's own key) → record. They
    /// count as the owner in triage only, never for authentication (hive-api only).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owner_aliases: BTreeMap<String, AliasRecord>,
}

/// An owner-approved posting key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AliasRecord {
    /// Display label, e.g. "Owner (TV)".
    pub label: String,
    /// When the owner approved it.
    pub approved_at: String,
}

fn is_hash(value: &str) -> bool {
    is_hex64(value) && !value.bytes().any(|b| b.is_ascii_uppercase())
}

fn text(value: Option<&Value>) -> String {
    crate::triage::store::js_string(value)
}

/// A grant flag: only a literal `true` counts, so old records load as off.
fn flag(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool) == Some(true)
}

fn truncate(value: String, max: usize) -> String {
    value.chars().take(max).collect()
}

fn entries<'a>(raw: &'a serde_json::Map<String, Value>, name: &str) -> Vec<(&'a String, &'a Value)> {
    match raw.get(name) {
        Some(Value::Object(map)) => map.iter().collect(),
        _ => Vec::new(),
    }
}

/// Parse the file leniently: malformed entries are dropped, as buzz-ui does.
pub fn parse_auth_store(raw: &Value) -> Res<AuthStore> {
    let Value::Object(data) = raw else {
        return Err(Error::new("Invalid auth store."));
    };
    let mut store = AuthStore::default();
    for (hash, value) in entries(data, "sessions") {
        let expires = value.get("expiresAt").and_then(Value::as_str);
        if !is_hash(hash) {
            continue;
        }
        let Some(expires) = expires else { continue };
        store.sessions.insert(
            hash.clone(),
            SessionRecord {
                created_at: text(value.get("createdAt")),
                expires_at: expires.to_string(),
                label: truncate(text(value.get("label")), 120),
            },
        );
    }
    for (id, until) in entries(data, "usedLogins") {
        if is_hash(id) {
            if let Some(until) = until.as_str() {
                store.used_logins.insert(id.clone(), until.to_string());
            }
        }
    }
    for (id, until) in entries(data, "usedNip98") {
        if is_hash(id) {
            if let Some(until) = until.as_str() {
                store.used_nip98.insert(id.clone(), until.to_string());
            }
        }
    }
    for (pubkey, value) in entries(data, "ownerAliases") {
        if is_hash(pubkey) {
            store.owner_aliases.insert(
                pubkey.clone(),
                AliasRecord {
                    label: truncate(text(value.get("label")), 60),
                    approved_at: text(value.get("approvedAt")),
                },
            );
        }
    }
    for (hash, value) in entries(data, "devices") {
        let scope = value.get("scope").and_then(Value::as_str).and_then(DeviceScope::parse);
        let (true, Some(scope)) = (is_hash(hash), scope) else {
            continue;
        };
        store.devices.insert(
            hash.clone(),
            DeviceRecord {
                id: text(value.get("id")),
                label: truncate(text(value.get("label")), 60),
                scope,
                created_at: text(value.get("createdAt")),
                desktop_view: flag(value.get("desktopView")),
                desktop_stop: flag(value.get("desktopStop")),
                displays: flag(value.get("displays")),
            },
        );
    }
    for (hash, value) in entries(data, "pairings") {
        let expires = value.get("expiresAt").and_then(Value::as_str);
        let (true, Some(expires)) = (is_hash(hash), expires) else {
            continue;
        };
        let approved = value.get("approved").and_then(|approved| {
            let scope = approved.get("scope").and_then(Value::as_str).and_then(DeviceScope::parse)?;
            Some(Approval {
                scope,
                id: text(approved.get("id")),
                desktop_view: flag(approved.get("desktopView")),
                desktop_stop: flag(approved.get("desktopStop")),
            })
        });
        store.pairings.insert(
            hash.clone(),
            PairingRecord {
                user_code: text(value.get("userCode")),
                label: truncate(text(value.get("label")), 60),
                expires_at: expires.to_string(),
                approved,
            },
        );
    }
    store.require_session = data.get("requireSession").and_then(Value::as_bool) == Some(true);
    Ok(store)
}

/// Read the store; a missing file is an empty store.
pub async fn read_auth_store(path: &Path) -> Res<AuthStore> {
    match read_json(path).await? {
        Some(raw) => parse_auth_store(&raw),
        None => Ok(AuthStore::default()),
    }
}

fn live<V>(map: &BTreeMap<String, V>, expiry: impl Fn(&V) -> &str, now: i64) -> BTreeMap<String, V>
where
    V: Clone,
{
    map.iter()
        .filter(|(_, v)| parse_ms(expiry(v)).is_some_and(|at| at > now))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Drop expired sessions, replay entries and pairings.
pub fn prune_auth(store: &AuthStore, now: i64) -> AuthStore {
    AuthStore {
        sessions: live(&store.sessions, |r| &r.expires_at, now),
        used_logins: live(&store.used_logins, |until| until, now),
        used_nip98: live(&store.used_nip98, |until| until, now),
        pairings: live(&store.pairings, |r| &r.expires_at, now),
        ..store.clone()
    }
}

/// Prune, apply `update` and persist, all under the in-process writer lock.
/// A failing `update` writes nothing, and neither does one that changes
/// nothing (an unauthenticated pairing poll must not cost a disk sync).
pub async fn mutate_auth<T>(path: &Path, now: i64, update: impl FnOnce(AuthStore) -> Res<(AuthStore, T)>) -> Res<T> {
    let lock = lock_for(path);
    let _guard = lock.lock().await;
    let before = read_auth_store(path).await?;
    let (store, result) = update(prune_auth(&before, now))?;
    if store != before {
        write_json_atomic(path, &store).await?;
    }
    Ok(result)
}

/// sha256 of text as lowercase hex.
pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// sha256 of bytes as lowercase hex.
pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// `n` random bytes.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::Rng;
    let mut bytes = [0u8; N];
    rand::rng().fill_bytes(&mut bytes);
    bytes
}

/// Constant-time equality for two lowercase hex strings of equal length.
pub fn safe_equal_hex(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    let hexy = |s: &str| !s.is_empty() && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    if a.len() != b.len() || !hexy(a) || !hexy(b) {
        return false;
    }
    a.as_bytes().ct_eq(b.as_bytes()).into()
}
