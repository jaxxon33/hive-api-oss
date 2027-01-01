//! Owner sessions: NIP-98 sign-in, cookie handling, sign-out.

use std::path::Path;

use axum::http::HeaderMap;

use super::nip98::replay_entry_expiry_ms;
use super::nip98::verify_login_event;
use super::store::{mutate_auth, random_bytes, sha256_hex, AuthStore, SessionRecord};
use crate::error::{Error, Res};
use crate::jstime::{iso_ms, parse_ms};

/// Session cookie name.
pub const SESSION_COOKIE: &str = "buzz_triage";
/// Header every browser write must carry.
pub const CSRF_HEADER: &str = "x-buzz-triage";
/// Path sign-in events are signed for.
pub const LOGIN_PATH: &str = "/api/auth/session";
const SESSION_DAYS: i64 = 30;
const MAX_SESSIONS: usize = 20;
/// Sign-in and per-request NIP-98 events must be this recent (seconds).
pub const LOGIN_WINDOW_SECS: i64 = 60;

/// The exact login URLs a sign-in event may be signed for.
pub fn login_urls(public_origins: &[String]) -> Vec<String> {
    public_origins.iter().map(|origin| format!("{}{LOGIN_PATH}", origin.trim_end_matches('/'))).collect()
}

/// Verify the sign-in event and mint a session. Each event works once.
/// Returns `(token, expiresAt)`.
pub async fn create_session(
    raw_event: &serde_json::Value,
    label: &str,
    owner_pubkey: &str,
    public_origins: &[String],
    file: &Path,
    now: i64,
) -> Res<(String, String)> {
    let event = verify_login_event(raw_event, owner_pubkey, &login_urls(public_origins), now)?;
    let label: String = label.chars().take(120).collect();
    mutate_auth(file, now, move |mut current| {
        if current.used_logins.contains_key(&event.id) {
            return Err(Error::new("sign-in event already used"));
        }
        let token = hex::encode(random_bytes::<32>());
        let expires_at = iso_ms(now + SESSION_DAYS * 86_400_000);
        let mut kept: Vec<(String, SessionRecord)> = current.sessions.clone().into_iter().collect();
        kept.sort_by_key(|(_, record)| std::cmp::Reverse(parse_ms(&record.created_at)));
        kept.truncate(MAX_SESSIONS - 1);
        current.sessions = kept.into_iter().collect();
        current.sessions.insert(
            sha256_hex(&token),
            SessionRecord { created_at: iso_ms(now), expires_at: expires_at.clone(), label },
        );
        current.used_logins.insert(event.id.clone(), iso_ms(replay_entry_expiry_ms(event.created_at, now)));
        Ok((current, (token, expires_at)))
    })
    .await
}

/// Sign a session out (no-op without a token).
pub async fn end_session(token: Option<&str>, file: &Path, now: i64) -> Res<()> {
    let Some(token) = token else { return Ok(()) };
    let hash = sha256_hex(token);
    mutate_auth(file, now, move |mut current| {
        current.sessions.remove(&hash);
        Ok((current, ()))
    })
    .await
}

/// Turn "require sign-in for every triage change" on or off.
pub async fn set_require_session(value: bool, file: &Path, now: i64) -> Res<()> {
    mutate_auth(file, now, move |mut current| {
        current.require_session = value;
        Ok((current, ()))
    })
    .await
}

/// The session token from all `Cookie` headers, if present once and well-formed.
/// Iterates every `Cookie` header field (for HTTP/2 split cookies) and rejects
/// ambiguous duplicate session cookies.
pub fn read_cookie(headers: &HeaderMap) -> Option<String> {
    let mut found: Option<&str> = None;
    for raw in headers.get_all(axum::http::header::COOKIE) {
        let Ok(header) = raw.to_str() else { continue };
        for part in header.split(';') {
            let part = part.trim();
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            if key == SESSION_COOKIE {
                if found.is_some() {
                    return None;
                }
                found = Some(value);
            }
        }
    }
    let value = found?;
    let ok = value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ok.then(|| value.to_string())
}

/// `Set-Cookie` value for a fresh session.
pub fn session_cookie(token: &str, expires_at: &str, now: i64) -> String {
    let max_age = ((parse_ms(expires_at).unwrap_or(now) - now) / 1000).max(0);
    format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={max_age}")
}

/// `Set-Cookie` value that clears the session.
pub fn cleared_session_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0")
}

/// Is `token` a live session in `store`?
pub fn session_valid(store: &AuthStore, token: Option<&str>, now: i64) -> bool {
    let Some(token) = token else { return false };
    store.sessions.get(&sha256_hex(token)).is_some_and(|record| parse_ms(&record.expires_at).is_some_and(|at| at > now))
}

/// CSRF guard for cookie-authenticated writes: the custom header forces a
/// CORS preflight (which this service never grants) and a present Origin must
/// be an HTTP(S) origin whose authority matches the host the request came in on.
pub fn same_origin_write(headers: &HeaderMap) -> bool {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if header(CSRF_HEADER) != Some("1") {
        return false;
    }
    let Some(origin) = header("origin") else {
        return true;
    };
    let host = header("x-forwarded-host")
        .and_then(|raw| raw.split(',').next())
        .or_else(|| header("host"))
        .map(str::trim)
        .unwrap_or("");
    if host.is_empty() {
        return false;
    }
    let Some((scheme, authority)) = origin.trim().split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@'])
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    authority.eq_ignore_ascii_case(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        map
    }

    #[test]
    fn read_cookie_supports_multiple_cookie_headers_and_rejects_duplicates() {
        let token = "ab".repeat(32);
        let other = "cd".repeat(32);
        let split = hdrs(&[("cookie", "a=1"), ("cookie", &format!("buzz_triage={token}; b=2"))]);
        assert_eq!(read_cookie(&split), Some(token.clone()));

        let dup_same = hdrs(&[("cookie", &format!("buzz_triage={other}; buzz_triage={token}"))]);
        assert_eq!(read_cookie(&dup_same), None);

        let dup_headers =
            hdrs(&[("cookie", &format!("buzz_triage={other}")), ("cookie", &format!("buzz_triage={token}"))]);
        assert_eq!(read_cookie(&dup_headers), None);
    }

    #[test]
    fn same_origin_write_rejects_empty_host_bad_scheme_and_origin_extras() {
        assert!(!same_origin_write(&hdrs(&[("x-buzz-triage", "1"), ("origin", "https://")])));
        assert!(!same_origin_write(&hdrs(&[("x-buzz-triage", "1"), ("host", ""), ("origin", "https://")])));
        assert!(!same_origin_write(&hdrs(&[("x-buzz-triage", "1"), ("host", "a:1"), ("origin", "evil://a:1")])));
        assert!(!same_origin_write(&hdrs(&[("x-buzz-triage", "1"), ("host", "a:1"), ("origin", "null")])));
        assert!(!same_origin_write(&hdrs(&[("x-buzz-triage", "1"), ("host", "a:1"), ("origin", "https://a:1/extra")])));
        assert!(!same_origin_write(&hdrs(&[("x-buzz-triage", "1"), ("host", "a:1"), ("origin", "https://user@a:1")])));
        assert!(same_origin_write(&hdrs(&[
            ("x-buzz-triage", "1"),
            ("host", "127.0.0.1:3101"),
            ("x-forwarded-host", "Buzz.Example:3100, internal:80"),
            ("origin", "https://buzz.example:3100"),
        ])));
    }
}
