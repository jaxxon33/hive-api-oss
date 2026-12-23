//! NIP-98 (kind 27235) verification, for the one-time sign-in event and for
//! per-request owner authentication (`Authorization: Nostr <base64 event>`).

use std::path::Path;

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use serde_json::Value;

use super::session::LOGIN_WINDOW_SECS;
use super::store::{mutate_auth, sha256_bytes_hex};
use crate::error::{Error, Res};
use crate::hex_id::{assert_hex128, assert_hex64};
use crate::jstime::iso_ms;

/// A signature-checked event with validated field types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedEvent {
    /// Event id (lowercase hex).
    pub id: String,
    /// Author pubkey (lowercase hex).
    pub pubkey: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Kind.
    pub kind: i64,
    /// Tags.
    pub tags: Vec<Vec<String>>,
    /// Content.
    pub content: String,
    /// Signature (lowercase hex).
    pub sig: String,
}

impl SignedEvent {
    /// Values of tags named `name` that have a non-empty first value.
    pub fn tag_values(&self, name: &str) -> Vec<&str> {
        self.tags
            .iter()
            .filter(|tag| tag.first().map(String::as_str) == Some(name))
            .filter_map(|tag| tag.get(1).map(String::as_str))
            .filter(|value| !value.is_empty())
            .collect()
    }

    /// How many tags are named `name`, empty values included.
    pub fn tag_count(&self, name: &str) -> usize {
        self.tags.iter().filter(|tag| tag.first().map(String::as_str) == Some(name)).count()
    }
}

fn integer(value: Option<&Value>, message: &str) -> Res<i64> {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15).map(|f| f as i64))
            .ok_or_else(|| Error::new(message)),
        _ => Err(Error::new(message)),
    }
}

fn string<'a>(value: Option<&'a Value>, label: &str) -> Res<&'a str> {
    value.and_then(Value::as_str).ok_or_else(|| Error::new(format!("{label} must be a string")))
}

fn tags(value: Option<&Value>) -> Res<Vec<Vec<String>>> {
    let Some(Value::Array(items)) = value else {
        return Err(Error::new("tags must be an array"));
    };
    items
        .iter()
        .enumerate()
        .map(|(index, tag)| {
            let invalid = || Error::new(format!("tag {index} is invalid"));
            let Value::Array(parts) = tag else { return Err(invalid()) };
            if parts.is_empty() {
                return Err(invalid());
            }
            parts.iter().map(|part| part.as_str().map(str::to_string).ok_or_else(invalid)).collect()
        })
        .collect()
}

/// Validate field types and the Schnorr signature (`parseSignedEvent`).
pub fn parse_signed_event(raw: &Value) -> Res<SignedEvent> {
    let Value::Object(event) = raw else {
        return Err(Error::new("event required"));
    };
    let parsed = SignedEvent {
        created_at: integer(event.get("created_at"), "created_at must be an integer unix timestamp")?,
        kind: integer(event.get("kind"), "kind must be an integer")?,
        id: assert_hex64(string(event.get("id"), "id")?, "id")?,
        pubkey: assert_hex64(string(event.get("pubkey"), "pubkey")?, "pubkey")?,
        tags: tags(event.get("tags"))?,
        content: string(event.get("content"), "content")?.to_string(),
        sig: assert_hex128(string(event.get("sig"), "sig")?, "sig")?,
    };
    let candidate = serde_json::json!({
        "id": parsed.id,
        "pubkey": parsed.pubkey,
        "created_at": parsed.created_at,
        "kind": parsed.kind,
        "tags": parsed.tags,
        "content": parsed.content,
        "sig": parsed.sig,
    });
    let valid = serde_json::from_value::<nostr::Event>(candidate).map(|event| event.verify().is_ok()).unwrap_or(false);
    if !valid {
        return Err(Error::new("invalid nostr signature"));
    }
    Ok(parsed)
}

fn assert_recent(event: &SignedEvent, window_secs: i64, now_ms: i64) -> Res<()> {
    // `i64::MIN.abs()` panics, and a signed event can carry any i64 timestamp.
    let delta = (now_ms / 1000).checked_sub(event.created_at).and_then(i64::checked_abs);
    if delta.is_none_or(|secs| secs > window_secs) {
        return Err(Error::new(format!("event timestamp is outside ±{window_secs}s")));
    }
    Ok(())
}

/// Validate a NIP-98 sign-in event: owner key, kind 27235, POST, signed within
/// the last minute, for exactly this deployment's login URL (scheme, host,
/// port and path), so an owner signature made for another site never works.
pub fn verify_login_event(raw: &Value, owner_pubkey: &str, allowed_urls: &[String], now_ms: i64) -> Res<SignedEvent> {
    let event = parse_signed_event(raw)?;
    if event.kind != 27235 {
        return Err(Error::new("sign-in event kind must be 27235"));
    }
    if event.pubkey != owner_pubkey.to_lowercase() {
        return Err(Error::new("sign-in must be signed by the owner key"));
    }
    assert_recent(&event, LOGIN_WINDOW_SECS, now_ms)?;
    let urls = event.tag_values("u");
    if event.tag_count("u") != 1 || urls.len() != 1 || !allowed_urls.iter().any(|allowed| allowed == urls[0]) {
        return Err(Error::new(format!("sign-in u tag must be {}", allowed_urls.join(" or "))));
    }
    let methods = event.tag_values("method");
    if event.tag_count("method") != 1 || methods.len() != 1 || !methods[0].eq_ignore_ascii_case("POST") {
        return Err(Error::new("sign-in method tag must be POST"));
    }
    Ok(event)
}

/// What a per-request NIP-98 check needs to know about the request.
#[derive(Debug, Clone)]
pub struct RequestFacts<'a> {
    /// HTTP method.
    pub method: &'a str,
    /// Path plus query, exactly as received.
    pub path_and_query: &'a str,
    /// Raw request body.
    pub body: &'a [u8],
}

/// Decode the `Authorization: Nostr <base64(JSON event)>` credential.
pub fn decode_nostr_header(value: &str) -> Res<Value> {
    let invalid = || Error::new("invalid Nostr authorization header");
    let token = value
        .get(..6)
        .filter(|scheme| scheme.eq_ignore_ascii_case("nostr "))
        .map(|_| value[6..].trim())
        .ok_or_else(invalid)?;
    let bytes = STANDARD.decode(token).or_else(|_| STANDARD_NO_PAD.decode(token)).map_err(|_| invalid())?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

/// Verify a per-request NIP-98 event as owner authentication.
///
/// Same checks as [`verify_caller_request`], and the signer must be the owner.
/// Replay protection is separate: see [`consume_nip98_event`].
pub fn verify_request_event(
    raw: &Value,
    owner_pubkey: &str,
    public_origins: &[String],
    request: &RequestFacts<'_>,
    now_ms: i64,
) -> Res<SignedEvent> {
    let event = verify_caller_request(raw, public_origins, request, now_ms)?;
    if event.pubkey != owner_pubkey.to_lowercase() {
        return Err(Error::new("NIP-98 event must be signed by the owner key"));
    }
    Ok(event)
}

/// Verify a per-request NIP-98 event from any signer: kind 27235, `created_at`
/// within ±60s, exactly one `u` tag equal to a configured public origin plus
/// the request's path and query, exactly one `method` tag equal to the request
/// method, and (for requests with a body) a `payload` tag equal to the hex
/// sha256 of the raw body. The caller's pubkey is [`SignedEvent::pubkey`].
///
/// Replay protection is separate: see [`consume_nip98_event`].
pub fn verify_caller_request(
    raw: &Value,
    public_origins: &[String],
    request: &RequestFacts<'_>,
    now_ms: i64,
) -> Res<SignedEvent> {
    let event = parse_signed_event(raw)?;
    if event.kind != 27235 {
        return Err(Error::new("NIP-98 event kind must be 27235"));
    }
    assert_recent(&event, LOGIN_WINDOW_SECS, now_ms)?;
    let urls = event.tag_values("u");
    let u_ok = event.tag_count("u") == 1
        && urls.len() == 1
        && public_origins.iter().any(|origin| format!("{origin}{}", request.path_and_query) == urls[0]);
    if !u_ok {
        return Err(Error::new("NIP-98 u tag must be the full request URL"));
    }
    let methods = event.tag_values("method");
    if event.tag_count("method") != 1 || methods.len() != 1 || !methods[0].eq_ignore_ascii_case(request.method) {
        return Err(Error::new(format!("NIP-98 method tag must be {}", request.method)));
    }
    let payloads = event.tag_values("payload");
    if !request.body.is_empty() {
        if event.tag_count("payload") != 1 || payloads.len() != 1 {
            return Err(Error::new("NIP-98 payload tag is required for requests with a body"));
        }
        if !payloads[0].eq_ignore_ascii_case(&sha256_bytes_hex(request.body)) {
            return Err(Error::new("NIP-98 payload does not match the request body"));
        }
    }
    Ok(event)
}

/// When a replay-cache entry for an event signed at `created_at` (unix
/// seconds) and first accepted at `now_ms` may be dropped. It must outlive the
/// whole inclusive freshness window of the event itself, which ends at
/// `created_at + LOGIN_WINDOW_SECS` (whole seconds), not just a fixed time
/// after first use: a future-dated event stays fresh for longer than that.
/// Two extra seconds cover the second-granularity check and clock rounding.
pub fn replay_entry_expiry_ms(created_at: i64, now_ms: i64) -> i64 {
    let after_first_use = now_ms.saturating_add(2 * LOGIN_WINDOW_SECS * 1000);
    let after_freshness = created_at.saturating_add(LOGIN_WINDOW_SECS).saturating_add(2).saturating_mul(1000);
    after_first_use.max(after_freshness)
}

/// Record the event id as used; a second use is a replay. Entries are kept
/// until the event could no longer pass the freshness check
/// ([`replay_entry_expiry_ms`]).
pub async fn consume_nip98_event(event_id: &str, created_at: i64, file: &Path, now_ms: i64) -> Res<()> {
    let id = event_id.to_string();
    mutate_auth(file, now_ms, move |mut current| {
        if current.used_nip98.contains_key(&id) {
            return Err(Error::new("NIP-98 event already used"));
        }
        current.used_nip98.insert(id, iso_ms(replay_entry_expiry_ms(created_at, now_ms)));
        Ok((current, ()))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(created_at: i64) -> SignedEvent {
        SignedEvent {
            id: "00".repeat(32),
            pubkey: "11".repeat(32),
            created_at,
            kind: 27235,
            tags: Vec::new(),
            content: String::new(),
            sig: "22".repeat(64),
        }
    }

    #[test]
    fn recent_check_rejects_overflowing_timestamps() {
        let now = 1_800_000_000_000;
        assert!(assert_recent(&event(i64::MIN), LOGIN_WINDOW_SECS, now).is_err());
        assert!(assert_recent(&event(i64::MAX), LOGIN_WINDOW_SECS, now).is_err());
        assert!(assert_recent(&event(now / 1000), LOGIN_WINDOW_SECS, now).is_ok());
        assert!(assert_recent(&event(now / 1000 - LOGIN_WINDOW_SECS), LOGIN_WINDOW_SECS, now).is_ok());
        assert!(assert_recent(&event(now / 1000 - LOGIN_WINDOW_SECS - 1), LOGIN_WINDOW_SECS, now).is_err());
    }
}
