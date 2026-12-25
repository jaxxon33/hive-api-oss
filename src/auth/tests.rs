//! Port of `triage-auth.test.ts`, plus per-request NIP-98 owner auth.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};

use super::gate::{authorize_owner_write, WriteAuth, WriteNeed};
use super::nip98::*;
use super::pairing::*;
use super::proposal::verify_proposal_token;
use super::session::*;
use super::store::*;
use crate::jstime::{iso_ms, now_ms};

const ORIGIN: &str = "https://hive.example.test:3100";

fn origins() -> Vec<String> {
    vec![ORIGIN.to_string()]
}

fn now_secs() -> u64 {
    (now_ms() / 1000) as u64
}

fn signed(keys: &Keys, kind: u16, tags: &[Vec<&str>], created_at: u64, content: &str) -> Value {
    let tags: Vec<Tag> =
        tags.iter().map(|t| Tag::parse(t.iter().map(|s| s.to_string()).collect::<Vec<_>>()).expect("tag")).collect();
    let event = EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(created_at))
        .sign_with_keys(keys)
        .expect("sign");
    serde_json::to_value(&event).expect("event json")
}

struct Login<'a> {
    kind: u16,
    u: &'a str,
    method: &'a str,
    created_at: u64,
}

impl Default for Login<'_> {
    fn default() -> Self {
        Self {
            kind: 27235,
            u: "https://hive.example.test:3100/api/auth/session",
            method: "POST",
            created_at: now_secs(),
        }
    }
}

fn login(keys: &Keys, o: Login<'_>) -> Value {
    signed(keys, o.kind, &[vec!["u", o.u], vec!["method", o.method]], o.created_at, "")
}

fn urls() -> Vec<String> {
    login_urls(&["https://hive.example.test:3100/".to_string()])
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("name"),
            HeaderValue::from_str(value).expect("value"),
        );
    }
    map
}

fn err_of<T>(result: crate::error::Res<T>) -> String {
    result.map(|_| ()).expect_err("expected an error").0
}

#[test]
fn sign_in_accepts_only_a_fresh_owner_signed_nip98_event_for_the_login_path() {
    let owner = Keys::generate();
    let other = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let ok = |event: &Value| verify_login_event(event, &owner_hex, &urls(), now_ms());
    assert_eq!(ok(&login(&owner, Login::default())).expect("valid").pubkey, owner_hex);
    assert!(err_of(ok(&login(&other, Login::default()))).contains("owner key"));
    assert!(err_of(ok(&login(&owner, Login { kind: 1, ..Login::default() }))).contains("27235"));
    assert!(err_of(ok(&login(&owner, Login { u: "https://x/api/triage", ..Login::default() }))).contains("u tag"));
    // Signed for another site (right path, wrong origin): refused.
    for u in [
        "https://unrelated.example/api/auth/session",
        "http://hive.example.test:3100/api/auth/session",
        "https://hive.example.test/api/auth/session",
        "https://hive.example.test:3101/api/auth/session",
        "https://hive.example.test:3100/api/auth/session?x=1",
    ] {
        assert!(err_of(ok(&login(&owner, Login { u, ..Login::default() }))).contains("u tag"), "{u}");
    }
    assert!(err_of(ok(&login(&owner, Login { method: "GET", ..Login::default() }))).contains("method"));
    // Extra u / method tags, including empty ones, are refused the same way
    // per-request NIP-98 refuses them.
    let two_u = signed(
        &owner,
        27235,
        &[
            vec!["u", "https://hive.example.test:3100/api/auth/session"],
            vec!["u", "https://hive.example.test:3100/api/auth/session"],
            vec!["method", "POST"],
        ],
        now_secs(),
        "",
    );
    assert!(err_of(ok(&two_u)).contains("u tag"));
    let empty_u = signed(
        &owner,
        27235,
        &[vec!["u", "https://hive.example.test:3100/api/auth/session"], vec!["u", ""], vec!["method", "POST"]],
        now_secs(),
        "",
    );
    assert!(err_of(ok(&empty_u)).contains("u tag"));
    let two_method = signed(
        &owner,
        27235,
        &[vec!["u", "https://hive.example.test:3100/api/auth/session"], vec!["method", "POST"], vec!["method", "POST"]],
        now_secs(),
        "",
    );
    assert!(err_of(ok(&two_method)).contains("method"));
    let old = Login { created_at: now_secs() - 600, ..Login::default() };
    assert!(err_of(ok(&login(&owner, old))).contains("outside"));
    let mut tampered = login(&owner, Login::default());
    tampered["content"] = json!("x");
    assert!(err_of(ok(&tampered)).contains("signature"));
}

#[tokio::test]
async fn a_sign_in_event_mints_one_0600_session_and_cannot_be_replayed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("triage-auth.json");
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let event = login(&owner, Login::default());
    let (token, _) = create_session(&event, "test", &owner_hex, &origins(), &file, now_ms()).await.expect("session");
    let store = read_auth_store(&file).await.expect("store");
    assert!(session_valid(&store, Some(&token), now_ms()));
    assert!(!session_valid(&store, Some(&"0".repeat(64)), now_ms()));
    assert_eq!(store.sessions.keys().next(), Some(&sha256_hex(&token)), "only the hash is stored");
    assert_eq!(std::fs::metadata(&file).expect("meta").permissions().mode() & 0o777, 0o600);
    let replay = create_session(&event, "replay", &owner_hex, &origins(), &file, now_ms()).await;
    assert!(err_of(replay).contains("already used"));
    let other =
        create_session(&login(&Keys::generate(), Login::default()), "other", &owner_hex, &origins(), &file, now_ms())
            .await;
    assert!(err_of(other).contains("owner key"));
}

#[test]
fn writes_need_the_csrf_header_and_a_same_origin_origin() {
    assert!(!same_origin_write(&headers(&[])));
    assert!(same_origin_write(&headers(&[("x-buzz-triage", "1")])));
    assert!(same_origin_write(&headers(&[("x-buzz-triage", "1"), ("host", "a:1"), ("origin", "https://a:1")])));
    assert!(!same_origin_write(&headers(&[
        ("x-buzz-triage", "1"),
        ("host", "a:1"),
        ("origin", "https://evil.example")
    ])));
    assert!(same_origin_write(&headers(&[
        ("x-buzz-triage", "1"),
        ("host", "127.0.0.1:3101"),
        ("x-forwarded-host", "buzz:3100"),
        ("origin", "https://buzz:3100"),
    ])));
    assert!(!same_origin_write(&headers(&[("x-buzz-triage", "0")])));
}

fn session_store(token: &str) -> AuthStore {
    let mut store = AuthStore::default();
    store.sessions.insert(
        sha256_hex(token),
        SessionRecord { created_at: String::new(), expires_at: iso_ms(now_ms() + 60_000), label: String::new() },
    );
    store
}

fn refusal(status: u16, error: &str) -> WriteAuth {
    WriteAuth::refuse(status, error)
}

#[test]
fn owner_only_actions_need_a_session_and_proposal_credentials_never_pass() {
    let token = "a".repeat(64);
    let store = session_store(&token);
    let csrf = [("x-buzz-triage", "1")];
    let cookie = format!("buzz_triage={token}");
    let with_cookie = [("x-buzz-triage", "1"), ("cookie", cookie.as_str())];
    let now = now_ms();
    let settle = WriteNeed::Action("settle");
    // Ordinary writes stay open until the owner turns on require-session.
    assert_eq!(
        authorize_owner_write(&headers(&csrf), &store, settle, now),
        WriteAuth::Ok { owner: false, device: None }
    );
    // Accepting suggestions always needs the session.
    assert!(!authorize_owner_write(&headers(&csrf), &store, WriteNeed::Owner, now).is_ok());
    assert_eq!(
        authorize_owner_write(&headers(&with_cookie), &store, WriteNeed::Owner, now),
        WriteAuth::Ok { owner: true, device: None }
    );
    // Expired or unknown cookies are not a session.
    let unknown = format!("buzz_triage={}", "b".repeat(64));
    assert!(!authorize_owner_write(
        &headers(&[("x-buzz-triage", "1"), ("cookie", unknown.as_str())]),
        &store,
        WriteNeed::Owner,
        now
    )
    .is_ok());
    // Require-session gates everything.
    let strict = AuthStore { require_session: true, ..store.clone() };
    assert!(!authorize_owner_write(&headers(&csrf), &strict, settle, now).is_ok());
    // A bearer (proposal) credential is refused even alongside a valid cookie.
    let bearer = format!("Bearer {}", "c".repeat(64));
    let mixed = [("x-buzz-triage", "1"), ("cookie", cookie.as_str()), ("authorization", bearer.as_str())];
    assert_eq!(
        authorize_owner_write(&headers(&mixed), &store, settle, now),
        refusal(403, "proposal credentials cannot change triage state")
    );
    // No CSRF header: refused even with a session.
    assert!(!authorize_owner_write(&headers(&[("cookie", cookie.as_str())]), &store, WriteNeed::Owner, now).is_ok());
    assert_eq!(
        authorize_owner_write(&headers(&[("cookie", cookie.as_str())]), &store, WriteNeed::Owner, now),
        refusal(403, "cross-site triage write refused")
    );
    assert_eq!(
        authorize_owner_write(&headers(&csrf), &store, WriteNeed::Owner, now),
        refusal(401, "sign in to do this")
    );
}

#[tokio::test]
async fn the_proposal_token_is_checked_against_its_stored_hash() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("proposal-token.sha256");
    let token = "d".repeat(64);
    let bearer = |t: &str| headers(&[("authorization", &format!("Bearer {t}"))]);
    assert!(!verify_proposal_token(&bearer(&token), &file).await, "no hash file");
    std::fs::write(&file, format!("{}\n", sha256_hex(&token))).expect("write");
    assert!(verify_proposal_token(&bearer(&token), &file).await);
    assert!(!verify_proposal_token(&bearer(&"e".repeat(64)), &file).await);
    assert!(!verify_proposal_token(&headers(&[]), &file).await);
    assert!(!verify_proposal_token(&headers(&[("cookie", &format!("buzz_triage={token}"))]), &file).await);
    // A device credential is not a proposal credential.
    assert!(!verify_proposal_token(&headers(&[("authorization", &format!("Device {token}"))]), &file).await);
}

#[tokio::test]
async fn device_pairing_start_approve_once_collect_the_token_once_then_act_within_scope() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("triage-auth.json");
    let now = now_ms();
    let started = start_pairing("Apple TV Lounge <script>", &file, now).await.expect("start");
    let (user_code, device_code) = (started.user_code.clone(), started.device_code.clone());
    assert_eq!(user_code.len(), 8);
    assert!(user_code.bytes().all(|c| b"ABCDEFGHJKMNPQRSTUVWXYZ23456789".contains(&c)));
    assert!(matches!(poll_pairing(&device_code, &file, now).await, Ok(PollResult::Pending { .. })));
    let store0 = read_auth_store(&file).await.expect("store");
    assert_eq!(pending_pairing(&store0, &user_code, now).map(|p| p.label), Some("Apple TV Lounge script".into()));
    // Codes are typed off a TV: dashes, spaces and case don't matter.
    let typed = format!(" {}-{} ", user_code[..4].to_lowercase(), &user_code[4..]);
    assert_eq!(normalize_user_code(&typed), Ok(user_code.clone()));
    assert!(err_of(normalize_user_code("ABC")).contains("8 characters"));
    assert!(err_of(approve_pairing("ZZZZZZZZ", DeviceScope::Triage, DesktopGrants::default(), &file, now).await)
        .contains("no pending pairing"));
    approve_pairing(&user_code, DeviceScope::Triage, DesktopGrants::default(), &file, now).await.expect("approve");
    assert!(
        err_of(approve_pairing(&user_code, DeviceScope::View, DesktopGrants::default(), &file, now).await)
            .contains("no pending pairing"),
        "approve only once"
    );
    let done = poll_pairing(&device_code, &file, now).await.expect("poll");
    let PollResult::Approved { token, .. } = done else { panic!("expected approval, got {done:?}") };
    assert!(
        matches!(poll_pairing(&device_code, &file, now).await, Ok(PollResult::Expired)),
        "token is handed out once"
    );
    let store = read_auth_store(&file).await.expect("store");
    assert_eq!(store.devices.keys().next(), Some(&sha256_hex(&token)), "only the hash is stored");
    let auth = format!("Device {token}");
    let device = headers(&[("x-buzz-triage", "1"), ("authorization", &auth)]);
    let strict = AuthStore { require_session: true, ..store.clone() };
    // Triage scope: ordinary writes pass, even when require-sign-in is on.
    assert!(authorize_owner_write(&device, &strict, WriteNeed::Action("settle"), now).is_ok());
    // Never owner-only actions.
    assert_eq!(
        authorize_owner_write(&device, &store, WriteNeed::Owner, now),
        refusal(403, "do this from your phone or desktop")
    );
    // CSRF header still required.
    assert!(
        !authorize_owner_write(&headers(&[("authorization", &auth)]), &store, WriteNeed::Action("settle"), now).is_ok()
    );
    // Unknown token.
    let unknown = headers(&[("x-buzz-triage", "1"), ("authorization", &format!("Device {}", "f".repeat(64)))]);
    assert!(!authorize_owner_write(&unknown, &store, WriteNeed::Action("settle"), now).is_ok());
    // Only the approved controls: settle, snooze, wake, undo.
    for action in ["settle", "snooze", "wake", "undo"] {
        assert!(authorize_owner_write(&device, &store, WriteNeed::Action(action), now).is_ok(), "{action}");
    }
    for action in [
        "pin",
        "unpin",
        "seed",
        "seed_done",
        "seed_resurface",
        "dismiss",
        "priority",
        "unsettle",
        "follow_up",
        "clear_follow_up",
        "accept",
    ] {
        assert_eq!(
            authorize_owner_write(&device, &strict, WriteNeed::Action(action), now),
            refusal(403, "do this from your phone or desktop"),
            "{action}"
        );
    }
    // Revoke.
    let record = list_devices(&store).remove(0);
    assert_eq!(revoke_device(&record.id, &file, now).await, Ok(true));
    let after = read_auth_store(&file).await.expect("store");
    assert_eq!(
        authorize_owner_write(&device, &after, WriteNeed::Action("settle"), now),
        refusal(401, "this device is not paired (or was revoked)")
    );
}

#[tokio::test]
async fn view_only_devices_cannot_write_and_pairings_expire_and_are_capped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("triage-auth.json");
    let now = now_ms();
    let started = start_pairing("Bedroom", &file, now).await.expect("start");
    approve_pairing(&started.user_code, DeviceScope::View, DesktopGrants::default(), &file, now)
        .await
        .expect("approve");
    let PollResult::Approved { token, scope, .. } = poll_pairing(&started.device_code, &file, now).await.expect("poll")
    else {
        panic!("expected approval")
    };
    assert_eq!(scope, DeviceScope::View);
    let store = read_auth_store(&file).await.expect("store");
    let device = headers(&[("x-buzz-triage", "1"), ("authorization", &format!("Device {token}"))]);
    assert_eq!(
        authorize_owner_write(&device, &store, WriteNeed::Action("settle"), now),
        refusal(403, "this device is view-only")
    );
    // Expiry: a pairing older than 10 minutes is gone.
    let later = now + 11 * 60_000;
    let stale = start_pairing("Old", &file, now).await.expect("start");
    assert!(matches!(poll_pairing(&stale.device_code, &file, later).await, Ok(PollResult::Expired)));
    // Cap on pairings in progress.
    for i in 0..5 {
        start_pairing(&format!("TV {i}"), &file, later).await.expect("start");
    }
    assert!(err_of(start_pairing("one too many", &file, later).await).contains("too many pairings"));
    assert!(err_of(normalize_user_code("O0I1L000")).contains("8 characters"), "ambiguous characters are not valid");
}

#[test]
fn poll_results_serialize_like_buzz_ui() {
    let pending = serde_json::to_value(PollResult::Pending { expires_at: "x".into() }).expect("json");
    assert_eq!(pending, json!({"status": "pending", "expiresAt": "x"}));
    assert_eq!(serde_json::to_value(PollResult::Expired).expect("json"), json!({"status": "expired"}));
    let approved = PollResult::Approved { token: "t".into(), scope: DeviceScope::Triage, label: "TV".into() };
    assert_eq!(
        serde_json::to_value(approved).expect("json"),
        json!({"status": "approved", "token": "t", "scope": "triage", "label": "TV"})
    );
}

#[test]
fn auth_store_files_from_buzz_ui_parse_and_round_trip() {
    let hash = "ab".repeat(32);
    let raw = json!({
        "sessions": { hash.clone(): {"createdAt": "2026-09-30T00:00:00.000Z", "expiresAt": "2026-10-30T00:00:00.000Z", "label": "Safari"}, "bad": {} },
        "requireSession": true,
        "usedLogins": { hash.clone(): "2026-09-30T00:02:00.000Z" },
        "devices": { hash.clone(): {"id": "11111111-1111-4111-8111-111111111111", "label": "TV", "scope": "view", "createdAt": "2026-09-30T00:00:00.000Z"} },
        "pairings": { hash.clone(): {"userCode": "ABCD2345", "label": "TV", "expiresAt": "2026-09-30T00:10:00.000Z", "approved": null} },
    });
    let store = parse_auth_store(&raw).expect("parse");
    assert_eq!(store.sessions.len(), 1);
    assert!(store.require_session);
    assert!(store.used_nip98.is_empty());
    // Written back identically (no usedNip98 key until the feature is used).
    assert_eq!(
        serde_json::to_value(&store).expect("json"),
        json!({
            "sessions": { hash.clone(): {"createdAt": "2026-09-30T00:00:00.000Z", "expiresAt": "2026-10-30T00:00:00.000Z", "label": "Safari"} },
            "requireSession": true,
            "usedLogins": { hash.clone(): "2026-09-30T00:02:00.000Z" },
            "devices": { hash.clone(): {"id": "11111111-1111-4111-8111-111111111111", "label": "TV", "scope": "view", "createdAt": "2026-09-30T00:00:00.000Z"} },
            "pairings": { hash: {"userCode": "ABCD2345", "label": "TV", "expiresAt": "2026-09-30T00:10:00.000Z", "approved": null} },
        })
    );
    assert!(parse_auth_store(&json!([])).is_err());
}

#[test]
fn cookies_are_read_and_written_like_buzz_ui() {
    let token = "ab".repeat(32);
    let h = headers(&[("cookie", &format!("a=b; buzz_triage={token}; c=d"))]);
    assert_eq!(read_cookie(&h), Some(token.clone()));
    assert_eq!(read_cookie(&headers(&[("cookie", "buzz_triage=short")])), None);
    assert_eq!(
        session_cookie(&token, &iso_ms(1_000_000 + 30_000), 1_000_000),
        format!("buzz_triage={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=30")
    );
    assert_eq!(cleared_session_cookie(), "buzz_triage=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0");
}

// ---- per-request NIP-98 owner authentication ---------------------------------

fn nip98(keys: &Keys, u: &str, method: &str, payload: Option<&str>, created_at: u64) -> Value {
    let mut tags = vec![vec!["u", u], vec!["method", method]];
    if let Some(p) = payload {
        tags.push(vec!["payload", p]);
    }
    signed(keys, 27235, &tags, created_at, "")
}

fn verify(event: &Value, owner: &Keys, req: &RequestFacts<'_>) -> Result<SignedEvent, String> {
    verify_request_event(event, &owner.public_key().to_hex(), &origins(), req, now_ms()).map_err(|e| e.0)
}

const DEVICES_URL: &str = "https://hive.example.test:3100/api/auth/devices?pair=ABCD2345";

fn get_req() -> RequestFacts<'static> {
    RequestFacts { method: "GET", path_and_query: "/api/auth/devices?pair=ABCD2345", body: b"" }
}

#[test]
fn nip98_accepts_a_fresh_owner_event_for_the_exact_url_and_method() {
    let owner = Keys::generate();
    let event = nip98(&owner, DEVICES_URL, "GET", None, now_secs());
    assert_eq!(verify(&event, &owner, &get_req()).map(|e| e.pubkey), Ok(owner.public_key().to_hex()));
}

#[test]
fn nip98_rejects_the_wrong_key_wrong_kind_and_a_tampered_event() {
    let (owner, other) = (Keys::generate(), Keys::generate());
    let wrong_key = nip98(&other, DEVICES_URL, "GET", None, now_secs());
    assert!(verify(&wrong_key, &owner, &get_req()).expect_err("key").contains("owner key"));
    let wrong_kind = signed(&owner, 1, &[vec!["u", DEVICES_URL], vec!["method", "GET"]], now_secs(), "");
    assert!(verify(&wrong_kind, &owner, &get_req()).expect_err("kind").contains("27235"));
    let mut tampered = nip98(&owner, DEVICES_URL, "GET", None, now_secs());
    tampered["content"] = json!("x");
    assert!(verify(&tampered, &owner, &get_req()).expect_err("sig").contains("signature"));
}

#[test]
fn nip98_rejects_stale_and_future_events_but_allows_the_60_second_window() {
    let owner = Keys::generate();
    for skew in [61_i64, 600, -61, -600] {
        let at = (now_secs() as i64 - skew) as u64;
        let event = nip98(&owner, DEVICES_URL, "GET", None, at);
        assert!(verify(&event, &owner, &get_req()).expect_err("skew").contains("outside"), "{skew}");
    }
    for skew in [0_i64, 30, -30, 55, -55] {
        let at = (now_secs() as i64 - skew) as u64;
        assert!(verify(&nip98(&owner, DEVICES_URL, "GET", None, at), &owner, &get_req()).is_ok(), "{skew}");
    }
}

#[test]
fn nip98_extreme_timestamps_are_rejected_without_overflow() {
    let owner = Keys::generate();
    // A JSON created_at of i64::MIN used to panic in `(now - created_at).abs()`.
    // Whether the signature check or the window check fires first, the call
    // must return an error.
    for created in [i64::MIN, i64::MIN + 1, i64::MAX, 0] {
        let mut event = nip98(&owner, DEVICES_URL, "GET", None, now_secs());
        event["created_at"] = json!(created);
        let err = verify(&event, &owner, &get_req()).expect_err("extreme timestamp");
        assert!(!err.is_empty(), "{created}: {err}");
    }
    assert_eq!(replay_entry_expiry_ms(i64::MAX, i64::MAX), i64::MAX);
    assert!(replay_entry_expiry_ms(i64::MIN, 0) > 0);
}

#[test]
fn nip98_requires_the_exact_full_url() {
    let owner = Keys::generate();
    for u in [
        "https://hive.example.test:3100/api/auth/devices",
        "https://hive.example.test:3100/api/auth/devices?pair=ABCD2346",
        "https://hive.example.test:3100/api/auth/devices?pair=ABCD2345&x=1",
        "https://other.example.test:3100/api/auth/devices?pair=ABCD2345",
        "http://hive.example.test:3100/api/auth/devices?pair=ABCD2345",
        "/api/auth/devices?pair=ABCD2345",
        "https://hive.example.test:3100/api/auth/devices?pair=ABCD2345/",
    ] {
        let event = nip98(&owner, u, "GET", None, now_secs());
        assert!(verify(&event, &owner, &get_req()).expect_err(u).contains("u tag"), "{u}");
    }
    // Exactly one u tag.
    let two = signed(
        &owner,
        27235,
        &[vec!["u", DEVICES_URL], vec!["u", "https://elsewhere.example/"], vec!["method", "GET"]],
        now_secs(),
        "",
    );
    assert!(verify(&two, &owner, &get_req()).expect_err("two u").contains("u tag"));
    let none = signed(&owner, 27235, &[vec!["method", "GET"]], now_secs(), "");
    assert!(verify(&none, &owner, &get_req()).expect_err("no u").contains("u tag"));
}

#[test]
fn nip98_accepts_any_configured_origin() {
    let owner = Keys::generate();
    let both = vec![ORIGIN.to_string(), "https://second.example.test".to_string()];
    let event = nip98(&owner, "https://second.example.test/api/auth/devices?pair=ABCD2345", "GET", None, now_secs());
    let result = verify_request_event(&event, &owner.public_key().to_hex(), &both, &get_req(), now_ms());
    assert!(result.is_ok());
}

#[test]
fn nip98_requires_exactly_one_matching_method_tag() {
    let owner = Keys::generate();
    let wrong = nip98(&owner, DEVICES_URL, "POST", None, now_secs());
    assert!(verify(&wrong, &owner, &get_req()).expect_err("method").contains("method"));
    let two =
        signed(&owner, 27235, &[vec!["u", DEVICES_URL], vec!["method", "GET"], vec!["method", "GET"]], now_secs(), "");
    assert!(verify(&two, &owner, &get_req()).expect_err("two methods").contains("method"));
    let none = signed(&owner, 27235, &[vec!["u", DEVICES_URL]], now_secs(), "");
    assert!(verify(&none, &owner, &get_req()).expect_err("no method").contains("method"));
}

#[test]
fn nip98_binds_the_payload_to_the_raw_body_bytes() {
    let owner = Keys::generate();
    let body: &[u8] = br#"{"action":"approve","userCode":"ABCD2345","scope":"view"}"#;
    let url = "https://hive.example.test:3100/api/auth/devices";
    let req = RequestFacts { method: "POST", path_and_query: "/api/auth/devices", body };
    let good = sha256_bytes_hex(body);
    assert!(verify(&nip98(&owner, url, "POST", Some(&good), now_secs()), &owner, &req).is_ok());
    // Uppercase hex is the same digest.
    assert!(verify(&nip98(&owner, url, "POST", Some(&good.to_uppercase()), now_secs()), &owner, &req).is_ok());
    // Missing payload tag on a request with a body.
    assert!(verify(&nip98(&owner, url, "POST", None, now_secs()), &owner, &req)
        .expect_err("missing")
        .contains("payload tag is required"));
    // Wrong digest, and a digest of a different body (one byte changed).
    let wrong = sha256_bytes_hex(b"{}");
    assert!(verify(&nip98(&owner, url, "POST", Some(&wrong), now_secs()), &owner, &req)
        .expect_err("wrong")
        .contains("does not match"));
    let tweaked: &[u8] = br#"{"action":"approve","userCode":"ABCD2345","scope":"triage"}"#;
    let tweaked_req = RequestFacts { body: tweaked, ..req.clone() };
    assert!(verify(&nip98(&owner, url, "POST", Some(&good), now_secs()), &owner, &tweaked_req)
        .expect_err("tweaked")
        .contains("does not match"));
    // Garbage is not a digest.
    assert!(verify(&nip98(&owner, url, "POST", Some("nothex"), now_secs()), &owner, &req).is_err());
    // Two payload tags are refused.
    let two = signed(
        &owner,
        27235,
        &[vec!["u", url], vec!["method", "POST"], vec!["payload", &good], vec!["payload", &good]],
        now_secs(),
        "",
    );
    assert!(verify(&two, &owner, &req).is_err());
    // A bodyless request needs no payload tag.
    let bodyless = RequestFacts { method: "POST", path_and_query: "/api/auth/devices", body: b"" };
    assert!(verify(&nip98(&owner, url, "POST", None, now_secs()), &owner, &bodyless).is_ok());
}

#[tokio::test]
async fn nip98_event_ids_are_single_use_and_expire_after_twice_the_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("triage-auth.json");
    let id = "ab".repeat(32);
    let now = now_ms();
    consume_nip98_event(&id, now / 1000, &file, now).await.expect("first use");
    let replay = consume_nip98_event(&id, now / 1000, &file, now + 1_000).await;
    assert!(err_of(replay).contains("already used"));
    let store = read_auth_store(&file).await.expect("store");
    assert_eq!(store.used_nip98.get(&id), Some(&iso_ms(now + 120_000)));
    // It is kept in the auth state file next to usedLogins.
    let raw: Value = serde_json::from_slice(&std::fs::read(&file).expect("read")).expect("json");
    assert!(raw["usedNip98"].get(&id).is_some());
    // After 2x the window the entry is pruned (the signature itself is long stale by then).
    consume_nip98_event(&id, now / 1000, &file, now + 121_000).await.expect("expired entry is pruned");
    // Other ids are independent.
    consume_nip98_event(&"cd".repeat(32), now / 1000, &file, now).await.expect("another id");
}

#[test]
fn nostr_authorization_headers_decode_and_reject_garbage() {
    let owner = Keys::generate();
    let event = nip98(&owner, DEVICES_URL, "GET", None, now_secs());
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, event.to_string());
    assert_eq!(decode_nostr_header(&format!("Nostr {encoded}")), Ok(event.clone()));
    assert_eq!(decode_nostr_header(&format!("nostr {encoded}")), Ok(event));
    for bad in ["Nostr ", "Nostr !!!", "Bearer abc", "Nostr e30", &format!("Basic {encoded}")] {
        let result = decode_nostr_header(bad);
        assert!(result.is_err() || result == Ok(json!({})), "{bad}");
    }
}

#[test]
fn old_device_records_load_with_both_desktop_grants_off() {
    let hash = "ab".repeat(32);
    let raw = json!({
        "devices": {hash.clone(): {"id": "d1", "label": "TV", "scope": "triage", "createdAt": "2026-10-01T00:00:00.000Z"}},
        "pairings": {"cd".repeat(32): {"userCode": "ABCD2345", "label": "TV", "expiresAt": "2099-01-01T00:00:00.000Z",
            "approved": {"scope": "triage", "id": "d2"}}},
    });
    let store = parse_auth_store(&raw).expect("parse");
    let device = &store.devices[&hash];
    assert!(!device.desktop_view && !device.desktop_stop);
    let approval = store.pairings.values().next().and_then(|p| p.approved.clone()).expect("approval");
    assert!(!approval.desktop_view && !approval.desktop_stop);
    // Only a literal `true` grants anything.
    let sloppy = json!({"devices": {hash.clone(): {"id": "d1", "label": "TV", "scope": "triage", "createdAt": "",
        "desktopView": "true", "desktopStop": 1}}});
    let device = parse_auth_store(&sloppy).expect("parse").devices[&hash].clone();
    assert!(!device.desktop_view && !device.desktop_stop);
}

#[tokio::test]
async fn desktop_grants_are_chosen_at_approval_and_changed_by_set_desktop_grants() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("triage-auth.json");
    let now = now_ms();
    let both = DesktopGrants { view: true, stop: true };
    // A view-scope device can never hold the Stop grant.
    let started = start_pairing("Den", &file, now).await.expect("start");
    assert!(
        err_of(approve_pairing(&started.user_code, DeviceScope::View, both, &file, now).await).contains("triage-scope")
    );
    approve_pairing(&started.user_code, DeviceScope::Triage, both, &file, now).await.expect("approve");
    let PollResult::Approved { token, .. } = poll_pairing(&started.device_code, &file, now).await.expect("poll") else {
        panic!("expected approval")
    };
    let store = read_auth_store(&file).await.expect("store");
    let device = store.devices[&sha256_hex(&token)].clone();
    assert!(device.desktop_view && device.desktop_stop);
    // The owner revokes Stop only.
    let view_only = DesktopGrants { view: true, stop: false };
    assert!(set_desktop_grants(&device.id, view_only, &file, now).await.expect("set"));
    let device = read_auth_store(&file).await.expect("store").devices[&sha256_hex(&token)].clone();
    assert!(device.desktop_view && !device.desktop_stop);
    assert!(!set_desktop_grants("no-such-id", view_only, &file, now).await.expect("set"));
    // A plain approval leaves both off.
    let second = start_pairing("Kitchen", &file, now).await.expect("start");
    approve_pairing(&second.user_code, DeviceScope::Triage, DesktopGrants::default(), &file, now)
        .await
        .expect("approve");
    let PollResult::Approved { token, .. } = poll_pairing(&second.device_code, &file, now).await.expect("poll") else {
        panic!("expected approval")
    };
    let device = read_auth_store(&file).await.expect("store").devices[&sha256_hex(&token)].clone();
    assert!(!device.desktop_view && !device.desktop_stop);
}

// ---- desktop gates -------------------------------------------------------------

fn desktop_store(session: &str, devices: &[(&str, DeviceScope, bool, bool)]) -> AuthStore {
    let mut store = session_store(session);
    for (token, scope, view, stop) in devices {
        store.devices.insert(
            sha256_hex(token),
            DeviceRecord {
                id: format!("id-{}", &token[..4]),
                label: "TV".into(),
                scope: *scope,
                created_at: iso_ms(0),
                desktop_view: *view,
                desktop_stop: *stop,
                displays: false,
            },
        );
    }
    store
}

#[test]
fn desktop_reads_need_the_owner_or_a_device_with_the_view_grant() {
    use super::gate::authorize_desktop_read as read;
    let (session, plain, viewer) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
    let mut store = desktop_store(
        &session,
        &[(&plain, DeviceScope::Triage, false, false), (&viewer, DeviceScope::View, true, false)],
    );
    let now = now_ms();
    // Nothing presented: refused even though require_session is off.
    store.require_session = false;
    assert_eq!(read(&headers(&[]), &store, now), refusal(401, "sign in or pair this device to see the desktop"));
    let cookie = format!("buzz_triage={session}");
    assert!(read(&headers(&[("cookie", &cookie)]), &store, now).is_ok());
    // A triage pairing without the grant is NOT widened; a view device with it is let in.
    let plain_auth = format!("Device {plain}");
    assert_eq!(
        read(&headers(&[("authorization", &plain_auth)]), &store, now),
        refusal(403, "this device may not see the desktop")
    );
    let viewer_auth = format!("Device {viewer}");
    assert!(read(&headers(&[("authorization", &viewer_auth)]), &store, now).is_ok());
    // Unknown / malformed device tokens and bearer credentials.
    let unknown = format!("Device {}", "9".repeat(64));
    assert!(!read(&headers(&[("authorization", &unknown)]), &store, now).is_ok());
    assert_eq!(
        read(&headers(&[("authorization", "Device nothex")]), &store, now),
        refusal(401, "this device is not paired (or was revoked)")
    );
    let bearer = format!("Bearer {}", "d".repeat(64));
    assert_eq!(
        read(&headers(&[("authorization", &bearer)]), &store, now),
        refusal(403, "proposal credentials cannot reach the desktop")
    );
    // A bearer riding along with a valid device, or a cookie, is refused.
    assert!(!read(&headers(&[("authorization", &viewer_auth), ("authorization", &bearer)]), &store, now).is_ok());
    assert!(!read(&headers(&[("cookie", &cookie), ("authorization", &bearer)]), &store, now).is_ok());
    // Two device headers are not one credential.
    assert_eq!(
        read(&headers(&[("authorization", &viewer_auth), ("authorization", &viewer_auth)]), &store, now),
        refusal(403, "send exactly one credential")
    );
    // A revoked device stops working at once.
    store.devices.clear();
    assert_eq!(
        read(&headers(&[("authorization", &viewer_auth)]), &store, now),
        refusal(401, "this device is not paired (or was revoked)")
    );
}

#[test]
fn desktop_stop_is_always_authenticated_and_needs_the_stop_grant_for_devices() {
    use super::gate::authorize_desktop_stop as stop;
    let (session, plain, stopper, view_only) = ("a".repeat(64), "b".repeat(64), "c".repeat(64), "e".repeat(64));
    let mut store = desktop_store(
        &session,
        &[
            (&plain, DeviceScope::Triage, true, false),
            (&stopper, DeviceScope::Triage, false, true),
            (&view_only, DeviceScope::View, true, true), // a hand-edited record: still refused
        ],
    );
    let now = now_ms();
    store.require_session = false;
    let csrf = ("x-buzz-triage", "1");
    // Anonymous same-origin write: refused even with require_session off.
    assert_eq!(stop(&headers(&[csrf]), &store, now), refusal(401, "sign in to stop the desktop"));
    assert!(!stop(&headers(&[]), &store, now).is_ok());
    let cookie = format!("buzz_triage={session}");
    assert!(stop(&headers(&[csrf, ("cookie", &cookie)]), &store, now).is_ok());
    // Cookie writes keep the CSRF check.
    assert_eq!(stop(&headers(&[("cookie", &cookie)]), &store, now), refusal(403, "cross-site desktop write refused"));
    let auth = |t: &str| format!("Device {t}");
    assert!(stop(&headers(&[csrf, ("authorization", &auth(&stopper))]), &store, now).is_ok());
    assert_eq!(
        stop(&headers(&[csrf, ("authorization", &auth(&plain))]), &store, now),
        refusal(403, "this device may not stop the desktop")
    );
    assert_eq!(
        stop(&headers(&[csrf, ("authorization", &auth(&view_only))]), &store, now),
        refusal(403, "this device is view-only")
    );
    assert_eq!(
        stop(&headers(&[("authorization", &auth(&stopper))]), &store, now),
        refusal(403, "cross-site desktop write refused")
    );
    let bearer = format!("Bearer {}", "d".repeat(64));
    assert_eq!(
        stop(&headers(&[csrf, ("authorization", &bearer)]), &store, now),
        refusal(403, "proposal credentials cannot reach the desktop")
    );
    assert!(
        !stop(&headers(&[csrf, ("authorization", &auth(&stopper)), ("authorization", &bearer)]), &store, now).is_ok()
    );
    store.devices.clear();
    assert_eq!(
        stop(&headers(&[csrf, ("authorization", &auth(&stopper))]), &store, now),
        refusal(401, "this device is not paired (or was revoked)")
    );
}

#[test]
fn authorize_owner_write_refuses_malformed_or_mixed_device_headers() {
    let now = crate::jstime::now_ms();
    let token = "1".repeat(64);
    let mut store = session_store(&token);
    let device_token = "d".repeat(64);
    store.devices.insert(
        sha256_hex(&device_token),
        DeviceRecord {
            id: "11111111-1111-4111-8111-111111111111".into(),
            label: "TV".into(),
            scope: DeviceScope::Triage,
            created_at: iso_ms(now),
            desktop_view: false,
            desktop_stop: false,
            displays: false,
        },
    );
    // A malformed Device header must never fall through to anonymous or cookie auth.
    let mut malformed = headers(&[("x-buzz-triage", "1"), ("cookie", &format!("buzz_triage={token}"))]);
    malformed.append("authorization", "Device not-hex".parse().unwrap());
    assert_eq!(
        authorize_owner_write(&malformed, &store, WriteNeed::Action("settle"), now),
        refusal(401, "this device is not paired (or was revoked)")
    );
    // Mixing Device with another Authorization header is refused.
    let mut mixed = headers(&[("x-buzz-triage", "1")]);
    mixed.append("authorization", format!("Device {device_token}").parse().unwrap());
    mixed.append("authorization", "Other something".parse().unwrap());
    assert_eq!(
        authorize_owner_write(&mixed, &store, WriteNeed::Action("settle"), now),
        refusal(403, "send exactly one credential")
    );
}
