//! Desktop live view: auth gates, fenced frame cache, Stop/Resume semantics.
//! The daemon is a stateful fake behind `DesktopTransport`; nothing here
//! runs ssh.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use common::*;
use hive_api::desktop::{CallFuture, DesktopService, DesktopTransport, TransportError, Tuning};
use serde_json::{json, Value};
use tokio::sync::watch;

const CSRF: (&str, &str) = ("x-buzz-triage", "1");
/// The daemon's epoch is an opaque id (this is the shape the real one sends).
const EPOCH: &str = "8a2e603bfe35c39fda101dffbca28de3";
const GEN: u64 = 5;

struct Daemon {
    state: &'static str,
    epoch: &'static str,
    gen: u64,
    persisted: bool,
    has_x: bool,
    display: &'static str,
    captures: i64,
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Observe,
    Control,
}

struct Fake {
    daemon: Mutex<Daemon>,
    calls: Mutex<Vec<(Role, Value)>>,
    /// Status and frame calls on the observe side wait for this to be true.
    view_gate: watch::Sender<bool>,
    /// Stop replies wait for this to be true (the daemon has already acted).
    stop_reply_gate: watch::Sender<bool>,
    hang_observe_status: AtomicBool,
    hang_stop: AtomicBool,
    hang_reset: AtomicBool,
    refuse_frame: Mutex<Option<Value>>,
}

struct Endpoint(Arc<Fake>, Role);

impl DesktopTransport for Endpoint {
    fn call(&self, request: Value, _timeout: Duration) -> CallFuture<'_> {
        Box::pin(self.0.handle(self.1, request))
    }
}

fn jpeg(tag: u8) -> Vec<u8> {
    vec![0xFF, 0xD8, 0xFF, 0xE0, tag, 0xFF, 0xD9]
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            daemon: Mutex::new(Daemon {
                state: "agent",
                epoch: EPOCH,
                gen: GEN,
                persisted: true,
                has_x: true,
                display: "disp-1",
                captures: 0,
            }),
            calls: Mutex::new(Vec::new()),
            view_gate: watch::channel(true).0,
            stop_reply_gate: watch::channel(true).0,
            hang_observe_status: AtomicBool::new(false),
            hang_stop: AtomicBool::new(false),
            hang_reset: AtomicBool::new(false),
            refuse_frame: Mutex::new(None),
        })
    }

    fn count(&self, op: &str) -> usize {
        self.calls.lock().expect("calls").iter().filter(|(_, r)| r["op"] == op).count()
    }

    fn total(&self) -> usize {
        self.calls.lock().expect("calls").len()
    }

    fn set(&self, f: impl FnOnce(&mut Daemon)) {
        f(&mut self.daemon.lock().expect("daemon"));
    }

    fn snapshot(&self) -> (&'static str, &'static str, u64, bool) {
        let d = self.daemon.lock().expect("daemon");
        (d.state, d.epoch, d.gen, d.persisted)
    }

    async fn handle(self: &Arc<Self>, role: Role, request: Value) -> Result<Value, TransportError> {
        self.calls.lock().expect("calls").push((role, request.clone()));
        let id = request["id"].clone();
        let op = request["op"].as_str().unwrap_or("").to_string();
        let with_id = |mut v: Value| {
            v["id"] = id.clone();
            v
        };
        match op.as_str() {
            "status" => {
                if role == Role::Observe {
                    if self.hang_observe_status.load(Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    self.wait_gate(&self.view_gate).await;
                }
                let d = self.daemon.lock().expect("daemon");
                Ok(with_id(json!({"ok": true, "state": d.state, "epoch": d.epoch, "gen": d.gen,
                    "holder_label": "claude-opus", "lease_id": "secret-lease", "persist_ok": d.persisted,
                    "uncontained": false, "egress_ok": true, "viewer_input": false, "viewer_view": true,
                    "frame_capture": "idle"})))
            }
            "view_frame" => {
                if let Some(refusal) = self.refuse_frame.lock().expect("refuse").clone() {
                    return Ok(with_id(refusal));
                }
                // The reply is fixed when the capture starts; the gate only delays delivery.
                let reply = {
                    let mut d = self.daemon.lock().expect("daemon");
                    d.captures += 1;
                    let frame = d.has_x.then(|| {
                        let bytes = jpeg(u8::try_from(d.gen).unwrap_or(0));
                        json!({"mime": "image/jpeg", "width": 1280, "height": 720, "src_width": 1920,
                            "src_height": 1080, "bytes": bytes.len(),
                            "data_b64": base64::engine::general_purpose::STANDARD.encode(&bytes)})
                    });
                    json!({"ok": true, "frame": frame, "state": d.state, "holder_label": "claude-opus",
                        "epoch": d.epoch, "gen": d.gen,
                        "display": d.has_x.then(|| json!({"instance_id": d.display, "name": ":99"})),
                        "captured_at": 1_800_000_000_000i64 + d.captures * 1000, "age_ms": 0})
                };
                self.wait_gate(&self.view_gate).await;
                Ok(with_id(reply))
            }
            "stop" => {
                if self.hang_stop.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                let persisted = {
                    let mut d = self.daemon.lock().expect("daemon");
                    d.state = "stopped";
                    d.gen += 1;
                    d.persisted
                };
                self.wait_gate(&self.stop_reply_gate).await;
                Ok(with_id(json!({"ok": true, "state": "stopped", "persisted": persisted})))
            }
            "reset" => {
                if self.hang_reset.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                let mut d = self.daemon.lock().expect("daemon");
                if request["ctl"]["epoch"] != json!(d.epoch) || request["ctl"]["gen"] != json!(d.gen) {
                    return Ok(with_id(json!({"ok": false, "code": "stale_owner_request"})));
                }
                d.state = "free";
                d.gen += 1;
                Ok(with_id(json!({"ok": true, "state": "free"})))
            }
            _ => Ok(with_id(json!({"ok": false, "code": "unknown_op"}))),
        }
    }

    async fn wait_gate(&self, gate: &watch::Sender<bool>) {
        let mut rx = gate.subscribe();
        let _ = rx.wait_for(|open| *open).await;
    }
}

fn tuning() -> Tuning {
    Tuning {
        status_timeout: Duration::from_millis(300),
        frame_timeout: Duration::from_millis(300),
        stop_timeout: Duration::from_millis(300),
        reset_timeout: Duration::from_millis(300),
        status_ttl: Duration::from_millis(40),
        min_frame_interval: Duration::from_millis(250),
        max_frame_age: Duration::from_millis(700),
        // The Resume tests below exercise the owner path; production keeps it off.
        resume_available: true,
    }
}

fn setup() -> (Harness, Arc<Fake>) {
    let fake = Fake::new();
    let service = DesktopService::new(
        Arc::new(Endpoint(fake.clone(), Role::Observe)),
        Arc::new(Endpoint(fake.clone(), Role::Control)),
        tuning(),
    );
    (harness_with_desktop(service), fake)
}

#[tokio::test]
async fn secure_control_advertises_only_public_origin_behind_existing_auth() {
    let (mut h, fake) = setup();
    let mut config = (*h.state.config).clone();
    config.desktop_control_origin = Some("https://worker.example.test".into());
    h.state.config = Arc::new(config);
    h.app = hive_api::routes::router(h.state.clone());
    assert_eq!(get(&h.app, "/api/desktop", &[]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fake.total(), 0);
    let auth = owner_auth(&h, "/api/desktop", "GET", None);
    let reply = get(&h.app, "/api/desktop", &[("authorization", &auth)]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["control_origin"], "https://worker.example.test");
    assert!(reply.json().get("ticket").is_none());
}

static EVENTS: AtomicU64 = AtomicU64::new(0);

/// A NIP-98 header. Each event is single-use and identical requests in one
/// second would sign to the same id, so every header carries a unique nonce tag.
fn owner_auth(h: &Harness, path: &str, method: &str, body: Option<&[u8]>) -> String {
    use sha2::Digest;
    let nonce = EVENTS.fetch_add(1, Ordering::SeqCst).to_string();
    let mut tags = vec![
        nostr::Tag::parse(["u", &format!("{ORIGIN}{path}")]).expect("u"),
        nostr::Tag::parse(["method", method]).expect("method"),
        nostr::Tag::parse(["nonce", &nonce]).expect("nonce"),
    ];
    if let Some(body) = body {
        tags.push(nostr::Tag::parse(["payload", &hex::encode(sha2::Sha256::digest(body))]).expect("payload"));
    }
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(27235), "")
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from_secs(now_secs()))
        .sign_with_keys(&h.owner)
        .expect("sign");
    let json = serde_json::to_string(&event).expect("json");
    format!("Nostr {}", base64::engine::general_purpose::STANDARD.encode(json))
}

async fn owner_get(h: &Harness, path: &str) -> Reply {
    get(&h.app, path, &[("authorization", &owner_auth(h, path, "GET", None))]).await
}

async fn owner_post(h: &Harness, path: &str, body: &Value) -> Reply {
    let text = body.to_string();
    let auth = owner_auth(h, path, "POST", Some(text.as_bytes()));
    send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("authorization", auth)
            .header("content-type", "application/json")
            .body(Body::from(text))
            .expect("request"),
    )
    .await
}

fn device(token: &str) -> String {
    format!("Device {token}")
}

async fn tv(h: &Harness, scope: &str, view: bool, stop: bool) -> String {
    pair_device_with(h, scope, json!({"desktopView": view, "desktopStop": stop})).await
}

fn header<'a>(reply: &'a Reply, name: &str) -> &'a str {
    reply.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

// ---- auth ---------------------------------------------------------------------

#[tokio::test]
async fn anonymous_requests_are_refused_even_with_require_session_off() {
    let (h, fake) = setup();
    // require_session is off by default; the same-origin header alone must not be enough.
    let state = get(&h.app, "/api/desktop", &[]).await;
    assert_eq!(state.status, StatusCode::UNAUTHORIZED);
    assert_eq!(get(&h.app, "/api/desktop/frame", &[]).await.status, StatusCode::UNAUTHORIZED);
    let stop = post(&h.app, "/api/desktop/stop", &[CSRF], &json!({})).await;
    assert_eq!(stop.status, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&h.app, "/api/desktop/stop", &[], &json!({})).await.status, StatusCode::FORBIDDEN);
    let resume = post(&h.app, "/api/desktop/resume", &[CSRF], &json!({"epoch": EPOCH, "gen": GEN})).await;
    assert_eq!(resume.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fake.total(), 0, "nothing reached the daemon");
}

#[tokio::test]
async fn bearer_and_mixed_credentials_are_refused_before_ssh() {
    let (h, fake) = setup();
    let token = tv(&h, "triage", true, true).await;
    let bearer = format!("Bearer {}", "d".repeat(64));
    for (method, path) in [("GET", "/api/desktop"), ("GET", "/api/desktop/frame")] {
        let reply = get(&h.app, path, &[("authorization", &bearer)]).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
        // A bearer next to a good device credential does not borrow its grant.
        let mixed = send(
            &h.app,
            Request::builder()
                .uri(path)
                .header("authorization", device(&token))
                .header("authorization", &bearer)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(mixed.status, StatusCode::FORBIDDEN, "mixed {path}");
        // NIP-98 owner signature together with a device or bearer header.
        let nostr = owner_auth(&h, path, "GET", None);
        let both = send(
            &h.app,
            Request::builder()
                .uri(path)
                .header("authorization", nostr)
                .header("authorization", device(&token))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_ne!(both.status, StatusCode::OK, "nostr+device {path}");
    }
    for path in ["/api/desktop/stop", "/api/desktop/resume"] {
        let reply = post(&h.app, path, &[CSRF, ("authorization", &bearer)], &json!({"epoch": EPOCH, "gen": 5})).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path}");
        let mixed = send(
            &h.app,
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header("x-buzz-triage", "1")
                .header("authorization", device(&token))
                .header("authorization", &bearer)
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await;
        assert_eq!(mixed.status, StatusCode::FORBIDDEN, "mixed {path}");
    }
    assert_eq!(fake.total(), 0);
}

#[tokio::test]
async fn old_device_records_without_grants_get_nothing() {
    let (h, fake) = setup();
    let token = "ab".repeat(32);
    let hash = hive_api::auth::store::sha256_hex(&token);
    let file = h.state.config.auth_store_path();
    std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
    // A record exactly as an earlier hive-api / buzz-ui wrote it: no desktop fields.
    let legacy = json!({"devices": {hash: {"id": "11111111-1111-4111-8111-111111111111", "label": "Old TV",
        "scope": "triage", "createdAt": "2026-09-30T00:00:00.000Z"}}});
    std::fs::write(&file, legacy.to_string()).expect("write");
    let auth = device(&token);
    assert_eq!(get(&h.app, "/api/desktop", &[("authorization", &auth)]).await.status, StatusCode::FORBIDDEN);
    assert_eq!(get(&h.app, "/api/desktop/frame", &[("authorization", &auth)]).await.status, StatusCode::FORBIDDEN);
    let stop = post(&h.app, "/api/desktop/stop", &[CSRF, ("authorization", &auth)], &json!({})).await;
    assert_eq!(stop.status, StatusCode::FORBIDDEN);
    // It still does its triage work.
    let triage = get(&h.app, "/api/triage?summary=1", &[("authorization", &auth)]).await;
    assert_eq!(triage.status, StatusCode::OK);
    // A fresh pairing with no grants is the same.
    let plain = pair_device(&h, "triage").await;
    assert_eq!(get(&h.app, "/api/desktop", &[("authorization", &device(&plain))]).await.status, StatusCode::FORBIDDEN);
    assert_eq!(fake.total(), 0);
}

#[tokio::test]
async fn view_only_devices_can_see_with_the_grant_but_never_stop() {
    let (h, fake) = setup();
    let viewer = tv(&h, "view", true, false).await;
    let seen = get(&h.app, "/api/desktop", &[("authorization", &device(&viewer))]).await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.error());
    let stop = post(&h.app, "/api/desktop/stop", &[CSRF, ("authorization", &device(&viewer))], &json!({})).await;
    assert_eq!((stop.status, stop.error().as_str()), (StatusCode::FORBIDDEN, "this device is view-only"));
    // The stop grant cannot be given to a view-scope device at all.
    let body = json!({"action": "set-desktop", "id": "11111111-1111-4111-8111-111111111111", "desktopStop": true});
    let refused = owner_post(&h, "/api/auth/devices", &body).await;
    assert!(refused.status == StatusCode::BAD_REQUEST || refused.status == StatusCode::NOT_FOUND);
    // A triage device with only the view grant sees but cannot stop.
    let triage_viewer = tv(&h, "triage", true, false).await;
    let stop = post(&h.app, "/api/desktop/stop", &[CSRF, ("authorization", &device(&triage_viewer))], &json!({})).await;
    assert_eq!(stop.status, StatusCode::FORBIDDEN);
    assert_eq!(fake.count("stop"), 0);
}

#[tokio::test]
async fn a_revoked_device_gets_nothing_even_with_a_warm_frame_cache() {
    let (h, fake) = setup();
    let token = tv(&h, "triage", true, true).await;
    let auth = device(&token);
    let warm = get(&h.app, "/api/desktop/frame", &[("authorization", &auth)]).await;
    assert_eq!(warm.status, StatusCode::OK);
    assert_eq!(fake.count("view_frame"), 1);
    let listed = owner_get(&h, "/api/auth/devices").await;
    let id = listed.json()["devices"][0]["id"].as_str().expect("id").to_string();
    assert_eq!(listed.json()["devices"][0]["desktopView"], json!(true));
    assert_eq!(listed.json()["devices"][0]["desktopStop"], json!(true));
    let revoked = owner_post(&h, "/api/auth/devices", &json!({"action": "revoke", "id": id})).await;
    assert_eq!(revoked.json()["revoked"], json!(true));
    let before = fake.total();
    for path in ["/api/desktop/frame", "/api/desktop"] {
        let reply = get(&h.app, path, &[("authorization", &auth)]).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(reply.bytes.is_empty() || reply.json().is_object());
        assert!(!reply.bytes.starts_with(&[0xFF, 0xD8]));
    }
    let stop = post(&h.app, "/api/desktop/stop", &[CSRF, ("authorization", &auth)], &json!({})).await;
    assert_eq!(stop.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fake.total(), before, "no daemon call and no cached frame for a revoked device");
}

#[tokio::test]
async fn an_explicitly_granted_tv_can_stop_and_the_owner_can_change_grants() {
    let (h, fake) = setup();
    let token = tv(&h, "triage", true, true).await;
    let auth = device(&token);
    // The CSRF header is still required for devices.
    assert_eq!(
        post(&h.app, "/api/desktop/stop", &[("authorization", &auth)], &json!({})).await.status,
        StatusCode::FORBIDDEN
    );
    let stop = post(&h.app, "/api/desktop/stop", &[CSRF, ("authorization", &auth)], &json!({})).await;
    assert_eq!(stop.status, StatusCode::OK, "{}", stop.error());
    assert_eq!(stop.json()["state"], json!("stopped"));
    assert_eq!(stop.json()["persisted"], json!(true));
    assert_eq!(stop.json()["ok"], json!(true));
    assert_eq!(fake.count("stop"), 1);
    assert_eq!(header(&stop, "cache-control"), "no-store");
    // The owner takes the grant away again.
    let listed = owner_get(&h, "/api/auth/devices").await;
    let id = listed.json()["devices"][0]["id"].as_str().expect("id").to_string();
    let set =
        owner_post(&h, "/api/auth/devices", &json!({"action": "set-desktop", "id": id, "desktopView": true})).await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.error());
    let again = post(&h.app, "/api/desktop/stop", &[CSRF, ("authorization", &auth)], &json!({})).await;
    assert_eq!(again.status, StatusCode::FORBIDDEN);
    // Devices cannot hand out grants, and bad values are refused.
    let by_device = post(
        &h.app,
        "/api/auth/devices",
        &[CSRF, ("authorization", &auth)],
        &json!({"action": "set-desktop", "id": id, "desktopStop": true}),
    )
    .await;
    assert_eq!(by_device.status, StatusCode::FORBIDDEN);
    let bad =
        owner_post(&h, "/api/auth/devices", &json!({"action": "set-desktop", "id": id, "desktopView": "yes"})).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn devices_can_never_resume_but_the_owner_can_with_the_observed_pair() {
    let (h, fake) = setup();
    let token = tv(&h, "triage", true, true).await;
    let auth = device(&token);
    let denied =
        post(&h.app, "/api/desktop/resume", &[CSRF, ("authorization", &auth)], &json!({"epoch": EPOCH, "gen": GEN}))
            .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(fake.count("reset"), 0);
    let missing = owner_post(&h, "/api/desktop/resume", &json!({"epoch": EPOCH})).await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    for epoch in [json!(1), json!(""), json!("a b")] {
        let bad = owner_post(&h, "/api/desktop/resume", &json!({"epoch": epoch, "gen": GEN})).await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{epoch}");
    }
    assert_eq!(fake.count("reset"), 0);
    let ok = owner_post(&h, "/api/desktop/resume", &json!({"epoch": EPOCH, "gen": GEN})).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.error());
    assert_eq!(ok.json()["state"], json!("free"));
    let sent = fake
        .calls
        .lock()
        .expect("calls")
        .iter()
        .find(|(_, r)| r["op"] == "reset")
        .map(|(_, r)| r.clone())
        .expect("reset");
    assert_eq!(sent["ctl"], json!({"epoch": EPOCH, "gen": GEN}));
}

#[tokio::test]
async fn a_disabled_feature_answers_after_auth_and_never_reaches_a_daemon() {
    let h = harness(FakeRelay::default());
    assert_eq!(get(&h.app, "/api/desktop", &[]).await.status, StatusCode::UNAUTHORIZED);
    let state = owner_get(&h, "/api/desktop").await;
    assert_eq!((state.status, state.json()), (StatusCode::OK, json!({"enabled": false})));
    assert_eq!(owner_get(&h, "/api/desktop/frame").await.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(owner_post(&h, "/api/desktop/stop", &json!({})).await.status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- state and frames -----------------------------------------------------------

#[tokio::test]
async fn state_reports_the_daemon_without_internal_fields_and_the_frame_age() {
    let (h, _fake) = setup();
    let none = owner_get(&h, "/api/desktop").await;
    assert_eq!(none.status, StatusCode::OK, "{}", none.error());
    let body = none.json();
    assert_eq!(body["enabled"], json!(true));
    assert_eq!(
        (body["state"].as_str(), body["epoch"].as_str(), body["gen"].as_u64()),
        (Some("agent"), Some(EPOCH), Some(5))
    );
    assert_eq!(body["holder"], json!("claude-opus"));
    assert_eq!(body["frame_age_ms"], Value::Null);
    assert_eq!(body["persist_ok"], json!(true));
    assert!(body.get("lease_id").is_none(), "the lease id stays inside");
    assert_eq!(header(&none, "cache-control"), "no-store");
    let frame = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(frame.status, StatusCode::OK);
    let after = owner_get(&h, "/api/desktop").await.json();
    assert!(after["frame_age_ms"].as_u64().is_some());
}

#[tokio::test]
async fn frames_carry_identity_headers_and_are_never_cacheable() {
    let (h, fake) = setup();
    let reply = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "content-type"), "image/jpeg");
    assert_eq!(header(&reply, "cache-control"), "no-store");
    assert_eq!(header(&reply, "x-desktop-epoch"), EPOCH);
    assert_eq!(header(&reply, "x-desktop-gen"), "5");
    assert_eq!(header(&reply, "x-desktop-display"), "disp-1");
    assert_eq!(header(&reply, "x-desktop-captured-at"), "2027-01-15T08:00:01.000Z");
    assert_eq!(header(&reply, "x-desktop-state"), "agent");
    assert_eq!(reply.bytes, jpeg(5));
    // Within the interval the same image is served; the daemon is not asked again.
    let again = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(again.bytes, reply.bytes);
    assert_eq!(fake.count("view_frame"), 1);
    // Later, a new capture.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(fake.count("view_frame"), 2);
}

#[tokio::test]
async fn viewers_share_one_capture_and_a_missing_x_server_is_a_204() {
    let (h, fake) = setup();
    // Viewers poll with a device token, as the apps do. (Each NIP-98 header is a
    // synced replay-cache write, which would serialise the requests.)
    let viewer = device(&tv(&h, "view", true, false).await);
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let app = h.app.clone();
        let auth = viewer.clone();
        tasks.push(tokio::spawn(async move { get(&app, "/api/desktop/frame", &[("authorization", &auth)]).await }));
    }
    for task in tasks {
        assert_eq!(task.await.expect("join").status, StatusCode::OK);
    }
    assert_eq!(fake.count("view_frame"), 1, "twelve viewers, one capture");
    tokio::time::sleep(Duration::from_millis(300)).await;
    fake.set(|d| d.has_x = false);
    let none = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(none.status, StatusCode::NO_CONTENT);
    assert!(none.bytes.is_empty());
    assert_eq!(header(&none, "cache-control"), "no-store");
    assert_eq!(header(&none, "x-desktop-state"), "agent");
    // The old picture is gone from the cache, not shown while there is no display.
    let state = owner_get(&h, "/api/desktop").await.json();
    assert_eq!(state["frame_age_ms"], Value::Null);
}

#[tokio::test]
async fn a_daemon_rate_limit_is_honoured_and_not_hammered() {
    let (h, fake) = setup();
    *fake.refuse_frame.lock().expect("refuse") =
        Some(json!({"ok": false, "code": "rate_limited", "retry_after_ms": 400}));
    let first = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(first.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(first.json()["retry_after_ms"], json!(400));
    let second = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fake.count("view_frame"), 1, "no second capture inside the window");
}

#[tokio::test]
async fn an_ssh_timeout_is_a_502_and_never_a_made_up_state() {
    let (h, fake) = setup();
    fake.hang_observe_status.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let reply = owner_get(&h, "/api/desktop").await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert!(reply.json().get("state").is_none());
    assert!(started.elapsed() < Duration::from_secs(3));
    // A frame that arrives after the deadline is not served either.
    fake.hang_observe_status.store(false, Ordering::SeqCst);
    fake.view_gate.send_replace(false);
    let frame = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(frame.status, StatusCode::BAD_GATEWAY);
    fake.view_gate.send_replace(true);
}

// ---- Stop, Resume and fencing ---------------------------------------------------

#[tokio::test]
async fn a_late_old_frame_after_stop_is_dropped_and_the_cache_stays_empty() {
    let (h, fake) = setup();
    // A capture starts under gen 5 and hangs inside the daemon.
    fake.view_gate.send_replace(false);
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop/frame", "GET", None);
    let slow = tokio::spawn(async move { get(&app, "/api/desktop/frame", &[("authorization", &auth)]).await });
    eventually("capture to start", || fake.count("view_frame") == 1).await;
    // Stop lands while it is in flight.
    let stop = owner_post(&h, "/api/desktop/stop", &json!({})).await;
    assert_eq!(stop.status, StatusCode::OK);
    fake.set(|d| d.has_x = true);
    fake.view_gate.send_replace(true);
    let late = slow.await.expect("join");
    // The old picture (or a timeout) must not come back as a frame.
    assert_eq!(late.status, StatusCode::NO_CONTENT, "pre-Stop frame served after Stop");
    assert_eq!(header(&late, "x-desktop-reason"), "superseded");
    assert!(!late.bytes.starts_with(&[0xFF, 0xD8]));
    // Nothing stale is cached: the next state read says stopped, with no frame age.
    let state = owner_get(&h, "/api/desktop").await.json();
    assert_eq!(state["state"], json!("stopped"));
    assert_eq!(state["frame_age_ms"], Value::Null);
    assert_eq!(state["gen"], json!(GEN + 1));
}

#[tokio::test]
async fn a_pre_stop_frame_that_finishes_inside_the_stop_window_is_still_dropped() {
    let (h, fake) = setup();
    // Stop's reply is held (the daemon has already stopped).
    fake.stop_reply_gate.send_replace(false);
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop/stop", "POST", Some(b"{}"));
    let stop = tokio::spawn(async move {
        send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/api/desktop/stop")
                .header("authorization", auth)
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await
    });
    eventually("stop to reach the daemon", || fake.count("stop") == 1).await;
    // While Stop is in flight nothing is captured or reported as current.
    let frame = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(frame.status, StatusCode::NO_CONTENT);
    assert_eq!(fake.count("view_frame"), 0);
    assert_eq!(owner_get(&h, "/api/desktop").await.status, StatusCode::SERVICE_UNAVAILABLE);
    fake.stop_reply_gate.send_replace(true);
    assert_eq!(stop.await.expect("join").status, StatusCode::OK);
}

#[tokio::test]
async fn a_stale_owner_resume_racing_a_stop_is_a_409_and_is_not_retried() {
    let (h, fake) = setup();
    // The owner looked at gen 5.
    let seen = owner_get(&h, "/api/desktop").await.json();
    assert_eq!((seen["epoch"].clone(), seen["gen"].clone()), (json!(EPOCH), json!(GEN)));
    // A Stop is mid-flight (daemon already at gen 6, reply held).
    fake.stop_reply_gate.send_replace(false);
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop/stop", "POST", Some(b"{}"));
    let stop = tokio::spawn(async move {
        send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/api/desktop/stop")
                .header("authorization", auth)
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await
    });
    eventually("daemon to apply the stop", || fake.snapshot().2 == GEN + 1).await;
    let resume = owner_post(&h, "/api/desktop/resume", &json!({"epoch": EPOCH, "gen": GEN})).await;
    assert_eq!(resume.status, StatusCode::CONFLICT);
    assert_eq!(resume.json()["code"], json!("stale_owner_request"));
    fake.stop_reply_gate.send_replace(true);
    assert_eq!(stop.await.expect("join").status, StatusCode::OK);
    // Exactly one reset reached the daemon, with the old pair; no fresher token was fetched and retried.
    let resets: Vec<Value> =
        fake.calls.lock().expect("calls").iter().filter(|(_, r)| r["op"] == "reset").map(|(_, r)| r.clone()).collect();
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["ctl"], json!({"epoch": EPOCH, "gen": GEN}));
    assert_eq!(fake.snapshot().0, "stopped", "the desktop stayed stopped");
    // A new, deliberate Resume with what the owner now sees works.
    let fresh = owner_get(&h, "/api/desktop").await.json();
    let ok = owner_post(&h, "/api/desktop/resume", &json!({"epoch": fresh["epoch"], "gen": fresh["gen"]})).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.error());
}

#[tokio::test]
async fn stop_is_not_queued_behind_a_hung_frame_or_status_call_under_polling_load() {
    let (h, fake) = setup();
    fake.view_gate.send_replace(false);
    fake.hang_observe_status.store(true, Ordering::SeqCst);
    let mut pollers = Vec::new();
    // Pollers use a device token, as the apps do; NIP-98 headers would each
    // add a synced replay-cache write and time the disk, not the Stop path.
    let viewer = device(&tv(&h, "view", true, false).await);
    for i in 0..30 {
        let app = h.app.clone();
        let path = if i % 2 == 0 { "/api/desktop/frame" } else { "/api/desktop" };
        let auth = viewer.clone();
        pollers.push(tokio::spawn(async move { get(&app, path, &[("authorization", &auth)]).await }));
    }
    eventually("a hung capture", || fake.count("view_frame") >= 1).await;
    let started = Instant::now();
    let stop = owner_post(&h, "/api/desktop/stop", &json!({})).await;
    let took = started.elapsed();
    assert_eq!(stop.status, StatusCode::OK, "{}", stop.error());
    assert!(took < Duration::from_millis(200), "Stop took {took:?} behind hung calls");
    assert_eq!(fake.count("stop"), 1);
    for poller in pollers {
        let reply = poller.await.expect("join");
        assert_ne!(reply.status, StatusCode::OK, "nothing hung may be reported as current");
    }
    fake.view_gate.send_replace(true);
}

#[tokio::test]
async fn a_stop_timeout_is_reconciled_through_status_and_never_claimed() {
    let (h, fake) = setup();
    fake.hang_stop.store(true, Ordering::SeqCst);
    // The daemon did stop; only the reply was lost (simulated by flipping the state).
    fake.set(|d| d.state = "stopped");
    let confirmed = owner_post(&h, "/api/desktop/stop", &json!({})).await;
    assert_eq!(confirmed.status, StatusCode::OK, "{}", confirmed.error());
    assert_eq!(confirmed.json()["reconciled"], json!(true));
    assert_eq!(confirmed.json()["state"], json!("stopped"));
    // Not stopped as far as status can tell: unknown, with what was seen.
    fake.set(|d| d.state = "agent");
    let unknown = owner_post(&h, "/api/desktop/stop", &json!({})).await;
    assert_eq!(unknown.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(unknown.json()["outcome"], json!("unknown"));
    assert_eq!(unknown.json()["observed_state"], json!("agent"));
    assert_eq!(fake.count("stop"), 2, "each press is one attempt; no hidden retries");
}

#[tokio::test]
async fn a_resume_timeout_is_unknown_and_reset_is_not_retried() {
    let (h, fake) = setup();
    fake.hang_reset.store(true, Ordering::SeqCst);
    let reply = owner_post(&h, "/api/desktop/resume", &json!({"epoch": EPOCH, "gen": GEN})).await;
    assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(reply.json()["outcome"], json!("unknown"));
    assert_eq!(reply.json()["observed_state"], json!("agent"));
    assert_eq!(fake.count("reset"), 1);
}

#[tokio::test]
async fn a_slow_capture_counts_toward_the_frame_age() {
    let fake = Fake::new();
    let mut tune = tuning();
    // The 400ms hold has to finish inside the capture timeout. The shared
    // 300ms timeout leaves too little room once the runner is busy.
    tune.frame_timeout = Duration::from_secs(5);
    let service = DesktopService::new(
        Arc::new(Endpoint(fake.clone(), Role::Observe)),
        Arc::new(Endpoint(fake.clone(), Role::Control)),
        tune,
    );
    let h = harness_with_desktop(service);
    fake.view_gate.send_replace(false);
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop/frame", "GET", None);
    let pending = tokio::spawn(async move { get(&app, "/api/desktop/frame", &[("authorization", &auth)]).await });
    // Age starts when the capture is sent. Wait for that, then hold the reply,
    // so a busy runner cannot spend the wait before the clock starts.
    eventually("capture started", || fake.count("view_frame") >= 1).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    fake.view_gate.send_replace(true);
    let reply = pending.await.expect("join");
    assert_eq!(reply.status, StatusCode::OK);
    let age: u64 = header(&reply, "x-desktop-frame-age-ms").parse().expect("age");
    assert!(age >= 300, "age {age} ms hides the capture time");
}

#[tokio::test]
async fn an_unproven_capture_cleanup_is_a_204_that_says_so_and_drops_the_old_picture() {
    let (h, fake) = setup();
    assert_eq!(owner_get(&h, "/api/desktop/frame").await.status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(300)).await;
    *fake.refuse_frame.lock().expect("refuse") =
        Some(json!({"ok": false, "code": "uncontained", "state": "agent", "epoch": EPOCH, "gen": GEN}));
    let refused = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(refused.status, StatusCode::NO_CONTENT);
    assert_eq!(header(&refused, "x-desktop-reason"), "uncontained");
    assert_eq!(owner_get(&h, "/api/desktop").await.json()["frame_age_ms"], Value::Null);
}

// Regressions from the PR #12 review.

#[tokio::test]
async fn an_observed_new_generation_never_brings_back_the_old_picture() {
    let fake = Fake::new();
    let mut tune = tuning();
    // Keep the rate-limit window longer than this test. A busy runner used to
    // expire it, start a new capture, and fail on that JPEG.
    tune.min_frame_interval = Duration::from_secs(30);
    let service = DesktopService::new(
        Arc::new(Endpoint(fake.clone(), Role::Observe)),
        Arc::new(Endpoint(fake.clone(), Role::Control)),
        tune,
    );
    let h = harness_with_desktop(service);
    let frame = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(frame.status, StatusCode::OK);
    assert_eq!(header(&frame, "x-desktop-gen"), "5");
    // Stopped by someone else (not through this service).
    fake.set(|d| {
        d.state = "stopped";
        d.gen += 1;
    });
    let state = owner_get(&h, "/api/desktop").await;
    assert_eq!(state.json()["gen"], json!(6));
    assert_eq!(state.json()["frame_age_ms"], Value::Null);
    // Inside the rate-limit window, so the fallback answers with no picture.
    let next = owner_get(&h, "/api/desktop/frame").await;
    assert!(!next.bytes.starts_with(&[0xFF, 0xD8]), "the old generation's picture came back");
    assert_eq!(fake.count("view_frame"), 1);
}

/// Status answers at once; frame replies wait on the view gate.
struct StatusFirst(Arc<Fake>);
impl DesktopTransport for StatusFirst {
    fn call(&self, request: Value, _timeout: Duration) -> CallFuture<'_> {
        let role = if request["op"] == "status" { Role::Control } else { Role::Observe };
        Box::pin(self.0.handle(role, request))
    }
}

#[tokio::test]
async fn a_late_reply_from_an_unseen_old_daemon_never_replaces_the_new_one() {
    let fake = Fake::new();
    let service = DesktopService::new(
        Arc::new(StatusFirst(fake.clone())),
        Arc::new(Endpoint(fake.clone(), Role::Control)),
        tuning(),
    );
    let h = harness_with_desktop(service);
    fake.view_gate.send_replace(false);
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop/frame", "GET", None);
    let old = tokio::spawn(async move { get(&app, "/api/desktop/frame", &[("authorization", &auth)]).await });
    eventually("old epoch capture", || fake.count("view_frame") == 1).await;
    // The daemon restarts before any old-epoch answer reached hive-api.
    fake.set(|d| {
        d.epoch = "new-epoch";
        d.gen = 1;
        d.state = "stopped";
    });
    let current = owner_get(&h, "/api/desktop").await;
    assert_eq!(current.json()["epoch"], json!("new-epoch"));
    fake.view_gate.send_replace(true);
    let late = old.await.expect("join");
    assert!(!late.bytes.starts_with(&[0xFF, 0xD8]), "the old daemon's picture was served");
    tokio::time::sleep(Duration::from_millis(60)).await;
    let after = owner_get(&h, "/api/desktop").await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.error());
    assert_eq!(after.json()["epoch"], json!("new-epoch"));
}

/// Every frame is a capture another caller started 200 ms earlier.
struct SharedEarlierCapture;
impl DesktopTransport for SharedEarlierCapture {
    fn call(&self, request: Value, _timeout: Duration) -> CallFuture<'_> {
        Box::pin(async move {
            Ok(json!({"id": request["id"], "ok": true, "state": "agent", "epoch": EPOCH, "gen": 5,
                "display": {"instance_id": "d", "name": ":99"},
                "captured_at": hive_api::jstime::now_ms() - 200, "age_ms": 200,
                "frame": {"mime": "image/jpeg", "width": 4, "height": 3, "bytes": 4, "data_b64": "/9j/2Q=="}}))
        })
    }
}

#[tokio::test]
async fn a_shared_earlier_capture_keeps_its_age() {
    let service = DesktopService::new(Arc::new(SharedEarlierCapture), Arc::new(SharedEarlierCapture), tuning());
    let h = harness_with_desktop(service);
    let frame = owner_get(&h, "/api/desktop/frame").await;
    assert_eq!(frame.status, StatusCode::OK);
    let age: u64 = header(&frame, "x-desktop-frame-age-ms").parse().expect("age");
    assert!(age >= 200, "an earlier shared capture was relabeled fresh: {age} ms");
}

// Follow-up to d93beef: a read's start order is not when its epoch was observed.
struct HeldStatus {
    fake: Arc<Fake>,
    status_gate: watch::Sender<bool>,
    status_started: AtomicBool,
}

impl DesktopTransport for HeldStatus {
    fn call(&self, request: Value, _timeout: Duration) -> CallFuture<'_> {
        Box::pin(async move {
            if request["op"] == "status" {
                self.status_started.store(true, Ordering::SeqCst);
                let mut gate = self.status_gate.subscribe();
                let _ = gate.wait_for(|open| *open).await;
                self.fake.handle(Role::Control, request).await
            } else {
                self.fake.handle(Role::Observe, request).await
            }
        })
    }
}

#[tokio::test]
async fn an_old_reply_started_after_the_adopting_read_still_cannot_replace_its_epoch() {
    let fake = Fake::new();
    let observe = Arc::new(HeldStatus {
        fake: fake.clone(),
        status_gate: watch::channel(false).0,
        status_started: AtomicBool::new(false),
    });
    let service = DesktopService::new(observe.clone(), Arc::new(Endpoint(fake.clone(), Role::Control)), tuning());
    let h = harness_with_desktop(service);
    fake.view_gate.send_replace(false);
    // Status gets ticket 1 but is held before it reaches the restarted daemon.
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop", "GET", None);
    let status = tokio::spawn(async move { get(&app, "/api/desktop", &[("authorization", &auth)]).await });
    eventually("status read start", || observe.status_started.load(Ordering::SeqCst)).await;
    // Frame gets ticket 2 and captures under the old daemon; delivery is held.
    let app = h.app.clone();
    let auth = owner_auth(&h, "/api/desktop/frame", "GET", None);
    let old = tokio::spawn(async move { get(&app, "/api/desktop/frame", &[("authorization", &auth)]).await });
    eventually("old epoch frame", || fake.count("view_frame") == 1).await;
    // Restart. The earlier-started status now reaches and observes the NEW epoch.
    fake.set(|d| {
        d.epoch = "new-epoch";
        d.gen = 1;
        d.state = "stopped";
    });
    observe.status_gate.send_replace(true);
    let current = status.await.expect("status join");
    assert_eq!(current.json()["epoch"], json!("new-epoch"));
    assert_eq!(current.json()["state"], json!("stopped"));
    fake.view_gate.send_replace(true);
    let late = old.await.expect("frame join");
    tokio::time::sleep(Duration::from_millis(60)).await;
    let after = owner_get(&h, "/api/desktop").await;
    assert!(
        !late.bytes.starts_with(&[0xFF, 0xD8]),
        "old reply started after the adopting read, but before adoption, displaced current epoch"
    );
    assert_eq!(after.status, StatusCode::OK);
    assert_eq!(after.json()["epoch"], json!("new-epoch"));
}

// Watch-role review (2026-10-16): with the watch key, Resume is refused
// before anything reaches the daemon.

#[tokio::test]
async fn resume_off_is_a_503_with_no_reset_sent_and_state_says_so() {
    let fake = Fake::new();
    let service = DesktopService::new(
        Arc::new(Endpoint(fake.clone(), Role::Observe)),
        Arc::new(Endpoint(fake.clone(), Role::Control)),
        Tuning { resume_available: false, ..tuning() },
    );
    let h = harness_with_desktop(service);
    let state = owner_get(&h, "/api/desktop").await;
    assert_eq!(state.status, StatusCode::OK);
    assert_eq!(state.json()["resume_available"], json!(false));
    fake.set(|d| d.state = "stopped");
    let reply = owner_post(&h, "/api/desktop/resume", &json!({"epoch": EPOCH, "gen": GEN})).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.error());
    assert_eq!(reply.json()["code"], json!("resume_unavailable"));
    // Even a malformed body is answered the same way, and nothing is sent.
    let junk = owner_post(&h, "/api/desktop/resume", &json!({"nope": 1})).await;
    assert_eq!(junk.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(fake.count("reset"), 0);
    // Auth still comes first: a device or nobody gets 401/403, not the 503.
    let anonymous = post(&h.app, "/api/desktop/resume", &[CSRF], &json!({"epoch": EPOCH, "gen": GEN})).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let token = tv(&h, "triage", true, true).await;
    let device_auth = device(&token);
    let denied = post(
        &h.app,
        "/api/desktop/resume",
        &[CSRF, ("authorization", &device_auth)],
        &json!({"epoch": EPOCH, "gen": GEN}),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(fake.count("reset"), 0);
    // Stop still works through the same service.
    let stop = owner_post(&h, "/api/desktop/stop", &json!({})).await;
    assert_eq!(stop.status, StatusCode::OK, "{}", stop.error());
}
