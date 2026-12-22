//! The web app: its files, the relay pass-through, and the sign-in checks
//! around both.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::Router;
use common::*;
use hive_api::routes::router;
use serde_json::{json, Value};

type Headers<'a> = &'a [(&'a str, &'a str)];
type Seen = Arc<Mutex<Vec<(String, HeaderMap, Vec<u8>)>>>;

/// A stand-in relay that records what reaches it.
async fn fake_relay() -> (String, Seen) {
    let seen: Seen = Seen::default();
    let log = seen.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
        let log = log.clone();
        async move {
            log.lock().expect("log").push((format!("{method} {uri}"), headers, body.to_vec()));
            if uri.path() == "/query" {
                return (StatusCode::UNAUTHORIZED, r#"{"error":"bad auth"}"#);
            }
            (StatusCode::OK, r#"{"accepted":true}"#)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let host = listener.local_addr().expect("addr").to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    (host, seen)
}

/// Sign in through the real endpoint; returns the session cookie pair.
async fn sign_in(app: &Router, owner: &nostr::Keys) -> String {
    let header = nostr_header(owner, "/api/auth/session", "POST", None);
    let raw = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        header.strip_prefix("Nostr ").expect("scheme"),
    )
    .expect("base64");
    let event: Value = serde_json::from_slice(&raw).expect("event");
    let reply = post(app, "/api/auth/session", &[("x-buzz-triage", "1")], &json!({ "event": event })).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    reply.headers["set-cookie"].to_str().expect("cookie").split(';').next().expect("pair").to_string()
}

struct Web {
    h: Harness,
    app: axum::Router,
    cookie: String,
    relay: Seen,
}

async fn setup() -> Web {
    let (host, relay) = fake_relay().await;
    let h = harness_requiring_auth();
    let web = h.dir.path().join("web");
    std::fs::create_dir_all(web.join("assets")).expect("dir");
    std::fs::write(web.join("index.html"), "<title>Hive</title>").expect("index");
    std::fs::write(web.join("assets/app-1.js"), "plain").expect("js");
    std::fs::write(web.join("assets/app-1.js.gz"), "zipped").expect("gz");
    std::fs::write(h.dir.path().join("secret.js"), "secret").expect("secret");
    let mut config = (*h.state.config).clone();
    config.web_dir = Some(web);
    config.nip98_events_url = format!("http://{host}/events");
    config.relay_url = format!("ws://{host}");
    let mut state = h.state.clone();
    state.config = Arc::new(config);
    let app = router(state);
    let cookie = sign_in(&app, &h.owner).await;
    Web { h, app, cookie, relay }
}

#[tokio::test]
async fn the_page_opens_without_a_session_and_locks_down_what_it_loads() {
    let web = setup().await;
    let page = get(&web.app, "/hive/", &[]).await;
    assert_eq!((page.status, page.bytes.as_slice()), (StatusCode::OK, &b"<title>Hive</title>"[..]));
    assert_eq!(page.headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(page.headers["cache-control"], "no-cache");
    let policy = page.headers["content-security-policy"].to_str().expect("policy");
    assert!(policy.contains("default-src 'none'") && policy.contains("script-src 'self';"), "{policy}");
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");

    let script = get(&web.app, "/hive/assets/app-1.js", &[]).await;
    assert_eq!(script.bytes, b"plain");
    assert!(script.headers["cache-control"].to_str().expect("cache").contains("immutable"));
    let zipped = get(&web.app, "/hive/assets/app-1.js", &[("accept-encoding", "br, gzip;q=0.8")]).await;
    assert_eq!(
        (zipped.bytes.as_slice(), &zipped.headers["content-encoding"]),
        (&b"zipped"[..], &"gzip".parse().unwrap())
    );

    for missing in ["/hive/../secret.js", "/hive/%2e%2e/secret.js", "/hive/..%2fsecret.js", "/hive/assets/none.js"] {
        assert_eq!(get(&web.app, missing, &[]).await.status, StatusCode::NOT_FOUND, "{missing}");
    }
    // Its data still needs the session.
    assert_eq!(get(&web.app, "/api/triage", &[]).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_tv_pairing_link_keeps_its_code() {
    let web = setup().await;
    let reply = get(&web.app, "/hive?pair=ABCD2345", &[]).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(reply.headers["location"], "/hive/?pair=ABCD2345");
}

#[tokio::test]
async fn without_a_web_folder_there_is_no_web_app() {
    let h = harness(FakeRelay::default());
    for path in ["/hive", "/hive/", "/hive/assets/app-1.js"] {
        assert_eq!(get(&h.app, path, &[]).await.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn signed_events_reach_the_relay_unchanged() {
    let web = setup().await;
    let body = json!({ "id": "x", "content": "héllo" });
    let headers = [
        ("cookie", web.cookie.as_str()),
        ("x-buzz-triage", "1"),
        ("x-relay-authorization", "Nostr c2lnbmVk"),
        ("content-type", "application/json"),
    ];
    let reply = post(&web.app, "/api/relay/events", &headers, &body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!((reply.json(), &reply.headers["x-hive-relay"]), (json!({ "accepted": true }), &"1".parse().unwrap()));

    let refused = post(&web.app, "/api/relay/query", &headers, &json!([])).await;
    assert_eq!((refused.status, refused.error()), (StatusCode::UNAUTHORIZED, "bad auth".into()));

    let seen = web.relay.lock().expect("seen");
    let (line, got, bytes) = &seen[0];
    assert_eq!(line, "POST /events");
    assert_eq!(got["authorization"], "Nostr c2lnbmVk");
    assert!(!got.contains_key("cookie"), "the owner session must stay here");
    assert_eq!(serde_json::from_slice::<Value>(bytes).expect("json"), body);
    assert_eq!(seen[1].0, "POST /query");
}

#[tokio::test]
async fn only_the_signed_in_owner_can_use_the_relay_routes() {
    let web = setup().await;
    let device = format!("Device {}", pair_device(&web.h, "triage").await);
    let cookie = web.cookie.as_str();
    let signed = ("x-relay-authorization", "Nostr c2lnbmVk");
    let csrf = ("x-buzz-triage", "1");
    let cases: [(&str, Headers, StatusCode); 5] = [
        ("anonymous", &[signed, csrf], StatusCode::UNAUTHORIZED),
        ("no CSRF header", &[signed, ("cookie", cookie)], StatusCode::FORBIDDEN),
        ("another site", &[signed, csrf, ("cookie", cookie), ("origin", "https://evil.test")], StatusCode::FORBIDDEN),
        ("paired device", &[signed, csrf, ("authorization", &device)], StatusCode::FORBIDDEN),
        ("unsigned", &[csrf, ("cookie", cookie)], StatusCode::BAD_REQUEST),
    ];
    for (name, headers, status) in cases {
        let reply = post(&web.app, "/api/relay/events", headers, &json!({})).await;
        assert_eq!(reply.status, status, "{name}: {}", reply.error());
    }
    assert!(web.relay.lock().expect("seen").is_empty());
}

#[tokio::test]
async fn revoking_a_device_forgets_its_push_registration() {
    let web = setup().await;
    let auth = format!("Device {}", pair_device(&web.h, "view").await);
    let token = "ab".repeat(32);
    let body = json!({ "token": token, "environment": "production", "deviceName": "phone" });
    let reply = post(&web.app, "/api/push/register", &[("authorization", &auth)], &body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let file = hive_api::push::push_path(&web.h.state);
    let saved = || serde_json::from_slice::<Value>(&std::fs::read(&file).expect("push.json")).expect("json");
    let id = saved()["devices"][&token]["hiveDeviceId"].as_str().expect("device id").to_string();

    let owner = [("cookie", web.cookie.as_str()), ("x-buzz-triage", "1")];
    let body = json!({ "action": "revoke", "id": id });
    let reply = post(&web.app, "/api/auth/devices", &owner, &body).await;
    assert_eq!(reply.json()["revoked"], json!(true), "{}", reply.error());
    assert_eq!(saved()["devices"], json!({}));
}

#[tokio::test]
async fn polling_an_unknown_pairing_code_does_not_write_the_sign_in_file() {
    let h = harness(FakeRelay::default());
    let body = json!({ "action": "poll", "deviceCode": "ab".repeat(32) });
    let reply = post(&h.app, "/api/auth/device", &[("x-buzz-triage", "1")], &body).await;
    assert_eq!(reply.json()["status"], json!("expired"));
    assert!(!h.state.config.auth_store_path().exists());
}

#[tokio::test]
async fn report_mode_refuses_nobody() {
    let h = harness(FakeRelay::default());
    let mut config = (*h.state.config).clone();
    config.auth_report = true;
    let mut state = h.state.clone();
    state.config = Arc::new(config);
    assert_eq!(get(&router(state), "/api/triage", &[]).await.status, StatusCode::OK);
}
