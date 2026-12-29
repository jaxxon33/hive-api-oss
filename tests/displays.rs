//! `/tv` and `/api/displays*`: adding a display with a code, who may use it,
//! what a ticket opens, honest states, and the optional bridge.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::routing::{get as route, post as route_post};
use axum::Router;
use common::*;
use futures_util::future::BoxFuture;
use hive_api::displays::{link_item, Bridge, Displays, Item};
use hive_api::error::Res;
use hive_api::media::{Blob, MediaStore};
use hive_api::routes::router;
use serde_json::{json, Value};

const HOST: &str = "relay.example.test";

struct OnePicture;
impl MediaStore for OnePicture {
    fn get<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Res<Option<Blob>>> {
        Box::pin(async { Ok(Some(Blob { bytes: b"PNG".to_vec(), content_type: "image/png".into() })) })
    }
}

fn sha() -> String {
    "ab".repeat(32)
}

fn picture() -> String {
    format!("https://{HOST}/media/{}.png", sha())
}

/// A server with one picture in thread 1, optionally with a bridge.
fn setup(bridge: Option<&str>, require_auth: bool) -> (Harness, Router) {
    let relay = || FakeRelay { blob_refs: vec![(id(1), sha())], ..FakeRelay::default() };
    let mut h = if require_auth { harness_requiring_auth_with(|_| relay()) } else { harness(relay()) };
    let mut state = h.state.clone().with_media(Arc::new(OnePicture));
    let mut config = (*state.config).clone();
    config.relay_host = HOST.into();
    config.display_bridge_url = bridge.map(str::to_string);
    state.displays = Arc::new(Displays::from_config(&config));
    state.config = Arc::new(config);
    let app = router(state.clone());
    h.state = state;
    (h, app)
}

/// An owner-signed POST.
async fn owner(h: &Harness, app: &Router, path: &str, mut body: Value) -> Reply {
    // Two equal requests in one second would sign to the same, already used, event.
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    body["call"] = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed).into();
    let text = body.to_string();
    let auth = nostr_header(&h.owner, path, "POST", Some(text.as_bytes()));
    post(app, path, &[("authorization", &auth)], &body).await
}

async fn list(h: &Harness, _: &Router) -> Value {
    serde_json::to_value(h.state.displays.list().await.unwrap_or_else(|e| panic!("{}", e.message))).expect("json")
}

async fn beat(app: &Router, token: &str, body: Value) -> Reply {
    let auth = format!("Display {token}");
    post(app, "/api/displays/receiver/beat", &[("authorization", &auth)], &body).await
}

async fn start(app: &Router) -> (String, String) {
    let started = post(app, "/api/displays/receiver/start", &[], &json!({})).await.json();
    (started["token"].as_str().expect("token").into(), started["code"].as_str().expect("code").into())
}

/// Add a display through the real endpoints: `(id, token)`.
async fn add(h: &Harness, app: &Router, name: &str) -> (String, String) {
    let (token, code) = start(app).await;
    let added = owner(h, app, "/api/displays", json!({ "code": code, "name": name })).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.error());
    (added.json()["id"].as_str().expect("id").into(), token)
}

#[tokio::test]
async fn a_browser_joins_with_a_code_and_shows_a_picture() {
    // Also with sign-in required for everything: a display has only its own token.
    for require_auth in [false, true] {
        let (h, app) = setup(None, require_auth);
        let page = get(&app, "/tv", &[]).await;
        assert_eq!(
            (page.status, page.headers["content-type"].as_bytes()),
            (StatusCode::OK, &b"text/html; charset=utf-8"[..])
        );

        let (token, code) = start(&app).await;
        assert_eq!(beat(&app, &token, json!({})).await.json(), json!({ "status": "pending", "code": code }));
        let typed = format!("{}-{}", code[..4].to_lowercase(), &code[4..]);
        let added = owner(&h, &app, "/api/displays", json!({ "code": typed, "name": "Kitchen tablet" })).await;
        let display = added.json()["id"].as_str().expect("id").to_string();
        let ready = beat(&app, &token, json!({})).await.json();
        assert_eq!(
            ready,
            json!({ "status": "paired", "name": "Kitchen tablet", "cmd": null, "url": null, "foreign": false })
        );
        assert_eq!(list(&h, &app).await["displays"][0]["state"], "ready");

        let body = json!({ "url": picture(), "root": id(1) });
        let sent = owner(&h, &app, &format!("/api/displays/{display}/show"), body).await;
        assert_eq!(sent.status, StatusCode::OK, "{}", sent.error());
        assert_eq!(list(&h, &app).await["displays"][0]["state"], "sending");

        let told = beat(&app, &token, json!({})).await.json();
        let (cmd, url) = (told["cmd"].clone(), told["url"].as_str().expect("url").to_string());
        let page = get(&app, &url, &[]).await;
        let html = String::from_utf8(page.bytes).expect("html");
        let src = html.split("src=\"").nth(1).and_then(|s| s.split('"').next()).expect("src").to_string();
        let image = get(&app, &src, &[]).await;
        assert_eq!((image.status, image.bytes.as_slice()), (StatusCode::OK, b"PNG".as_slice()));
        assert_eq!(image.headers["content-type"], "image/png");
        assert_eq!(image.headers["content-security-policy"], "default-src 'none'; sandbox");

        // Switching to it is not proof; the page reporting itself is.
        beat(&app, &token, json!({ "cmd": cmd, "ticks": 0 })).await;
        assert_eq!(list(&h, &app).await["displays"][0]["state"], "sending");
        beat(&app, &token, json!({ "cmd": cmd, "ticks": 2 })).await;
        let shown = list(&h, &app).await;
        assert_eq!(
            (&shown["displays"][0]["state"], &shown["displays"][0]["showing"]["kind"]),
            (&json!("displayed"), &json!("image"))
        );

        // Stopping ends the ticket as well as the picture.
        owner(&h, &app, &format!("/api/displays/{display}/stop"), json!({})).await;
        assert_eq!(beat(&app, &token, json!({ "cmd": cmd, "ticks": 3 })).await.json()["cmd"], Value::Null);
        assert_eq!(get(&app, &src, &[]).await.status, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8(get(&app, &url, &[]).await.bytes).expect("html").contains("/media/"));
    }
}

#[tokio::test]
async fn sending_something_else_ends_the_last_ticket() {
    let (h, app) = setup(None, false);
    let (display, token) = add(&h, &app, "TV").await;
    let show = format!("/api/displays/{display}/show");
    beat(&app, &token, json!({})).await;
    owner(&h, &app, &show, json!({ "url": picture(), "root": id(1) })).await;
    let first = beat(&app, &token, json!({})).await.json()["url"].as_str().expect("url").replace("content", "media");
    assert_eq!(get(&app, &first, &[]).await.status, StatusCode::OK);
    // A picture that loads fast is confirmed by the first report about it.
    let cmd = beat(&app, &token, json!({})).await.json()["cmd"].clone();
    beat(&app, &token, json!({ "cmd": cmd, "ticks": 1 })).await;
    assert_eq!(list(&h, &app).await["displays"][0]["state"], "displayed");
    owner(&h, &app, &show, json!({ "url": "https://status.example.test/wall" })).await;
    assert_eq!(get(&app, &first, &[]).await.status, StatusCode::NOT_FOUND);
    let told = beat(&app, &token, json!({})).await.json();
    assert_eq!((&told["url"], &told["foreign"]), (&json!("https://status.example.test/wall"), &json!(true)));
    beat(&app, &token, json!({ "cmd": told["cmd"], "ticks": 0 })).await;
    let shown = list(&h, &app).await;
    assert_eq!(shown["displays"][0]["state"], "unconfirmed");
    assert_eq!(shown["displays"][0]["showing"]["title"], "status.example.test");
}

#[tokio::test]
async fn only_the_owner_and_granted_devices_use_displays() {
    let (h, app) = setup(None, false);
    let (display, token) = add(&h, &app, "TV").await;
    beat(&app, &token, json!({})).await;
    let show = format!("/api/displays/{display}/show");
    let link = json!({ "url": "https://example.test/" });
    let csrf = ("x-buzz-triage", "1");

    let signed = nostr_header(&h.owner, "/api/displays", "GET", None);
    assert_eq!(get(&app, "/api/displays", &[("authorization", &signed)]).await.json(), list(&h, &app).await);
    assert_eq!(get(&app, "/api/displays", &[]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&app, &show, &[csrf], &link).await.status, StatusCode::UNAUTHORIZED);
    // A display's own token opens nothing else.
    let badge = format!("Display {token}");
    for path in ["/api/displays", "/api/auth/devices"] {
        assert_eq!(get(&app, path, &[("authorization", &badge)]).await.status, StatusCode::UNAUTHORIZED, "{path}");
    }

    let auth = format!("Device {}", pair_device(&h, "triage").await);
    let device = [("authorization", auth.as_str()), csrf];
    assert_eq!(get(&app, "/api/displays", &device[..1]).await.status, StatusCode::FORBIDDEN);
    assert_eq!(post(&app, &show, &device, &link).await.status, StatusCode::FORBIDDEN);
    let me = get(&app, "/api/auth/device", &device[..1]).await.json();
    assert_eq!(me["displays"], false);
    let grant = json!({ "action": "set-displays", "id": me["id"], "displays": true });
    assert_eq!(post(&app, "/api/auth/devices", &device, &grant).await.status, StatusCode::FORBIDDEN);
    assert_eq!(owner(&h, &app, "/api/auth/devices", grant).await.status, StatusCode::OK);

    assert_eq!(get(&app, "/api/displays", &device[..1]).await.status, StatusCode::OK);
    assert_eq!(post(&app, &show, &device[..1], &link).await.status, StatusCode::FORBIDDEN, "no CSRF header");
    assert_eq!(post(&app, &show, &device, &link).await.status, StatusCode::OK);
    // Changing the list stays with the owner.
    for (path, body) in [
        (format!("/api/displays/{display}/rename"), json!({ "name": "X" })),
        (format!("/api/displays/{display}/remove"), json!({})),
        ("/api/displays".to_string(), json!({ "code": "ABCDEFGH", "name": "X" })),
    ] {
        assert_eq!(post(&app, &path, &device, &body).await.status, StatusCode::FORBIDDEN, "{path}");
    }

    let viewer = format!("Device {}", pair_device(&h, "view").await);
    let id = get(&app, "/api/auth/device", &[("authorization", &viewer)]).await.json()["id"].clone();
    let grant = json!({ "action": "set-displays", "id": id, "displays": true });
    assert_eq!(owner(&h, &app, "/api/auth/devices", grant).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn private_items_must_be_in_the_thread_and_links_must_be_web_addresses() {
    let (h, app) = setup(None, false);
    let (display, token) = add(&h, &app, "TV").await;
    let show = format!("/api/displays/{display}/show");
    beat(&app, &token, json!({ "secure": true })).await;
    for (body, status) in [
        (json!({ "url": picture(), "root": id(2) }), StatusCode::NOT_FOUND),
        (json!({ "url": picture() }), StatusCode::BAD_REQUEST),
        (json!({ "url": "file:///etc/passwd" }), StatusCode::BAD_REQUEST),
        (json!({ "url": "javascript:alert(1)" }), StatusCode::BAD_REQUEST),
        (json!({ "url": "https://user:secret@example.test/" }), StatusCode::BAD_REQUEST),
        // This display loaded Hive over HTTPS, where browsers block http pages.
        (json!({ "url": "http://192.0.2.1/" }), StatusCode::CONFLICT),
    ] {
        let reply = owner(&h, &app, &show, body.clone()).await;
        assert_eq!(reply.status, status, "{body}: {}", reply.error());
    }
    assert_eq!(beat(&app, &token, json!({})).await.json()["cmd"], Value::Null);
}

#[tokio::test]
async fn a_display_that_has_not_called_in_is_refused_and_a_removed_one_is_forgotten() {
    let (h, app) = setup(None, false);
    let (display, token) = add(&h, &app, "Kitchen").await;
    let show = format!("/api/displays/{display}/show");
    let refused = owner(&h, &app, &show, json!({ "url": "https://example.test/" })).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert!(refused.error().contains("Kitchen isn't connected"), "{}", refused.error());

    owner(&h, &app, &format!("/api/displays/{display}/rename"), json!({ "name": "Hall" })).await;
    assert_eq!(list(&h, &app).await["displays"][0]["name"], "Hall");
    // Kept across a restart, without the token itself.
    let stored = std::fs::read_to_string(h.state.config.state_dir().join("displays.json")).expect("file");
    assert!(stored.contains("Hall") && !stored.contains(&token));
    let again = Displays::from_config(&h.state.config);
    assert_eq!(again.list().await.expect("list").displays[0].name, "Hall");

    assert_eq!(owner(&h, &app, &format!("/api/displays/{display}/remove"), json!({})).await.status, StatusCode::OK);
    assert_eq!(beat(&app, &token, json!({})).await.status, StatusCode::UNAUTHORIZED);
}

#[test]
fn youtube_links_become_the_player() {
    for link in [
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10",
        "https://youtu.be/dQw4w9WgXcQ?si=x",
        "https://m.youtube.com/shorts/dQw4w9WgXcQ",
    ] {
        let (item, title) = link_item(link).expect("link");
        let url = "https://www.youtube.com/embed/dQw4w9WgXcQ?autoplay=1&rel=0".to_string();
        assert_eq!((item, title.as_str()), (Item::Link { url }, "YouTube"));
    }
    let (item, _) = link_item("https://www.youtube.com/@someone").expect("link");
    assert_eq!(item, Item::Link { url: "https://www.youtube.com/@someone".into() });
}

// ---- Bridge -------------------------------------------------------------------

#[derive(Default)]
struct Tv {
    calls: Vec<String>,
    cmd: Option<String>,
    alive: bool,
    confirmed: bool,
    refuse_off: bool,
    /// The receiver takes a while to call in after a wake.
    slow_receiver: bool,
}
type Shared = Arc<Mutex<Tv>>;

async fn bridge() -> (String, Shared) {
    let tv = Shared::default();
    let app = Router::new()
        .route(
            "/api/screens",
            route(|| async {
                axum::Json(json!({
                    "lounge": { "name": "Lounge TV", "content_base": "http://192.0.2.10:8790/", "ip": "192.0.2.11" },
                    "no/good": { "content_base": "http://x" },
                    "old": { "ip": "192.0.2.12" },
                }))
            }),
        )
        .route(
            "/api/status/{id}",
            route(|State(tv): State<Shared>, Path(_): Path<String>| async move {
                let tv = tv.lock().expect("lock");
                axum::Json(json!({
                    "cmd": tv.cmd, "tv_alive": tv.alive, "receiver_on_cmd": tv.alive, "confirmed": tv.confirmed,
                    "power": if tv.alive { "on" } else { "standby" },
                }))
            }),
        )
        .route(
            "/api/s/{id}",
            route_post(|State(tv): State<Shared>, axum::Json(body): axum::Json<Value>| async move {
                let mut tv = tv.lock().expect("lock");
                tv.calls.push(format!("show {}", body["url"].as_str().unwrap_or_default()));
                let cmd = format!("c{}", tv.calls.len());
                tv.cmd = Some(cmd.clone());
                axum::Json(json!({ "cmd": cmd }))
            }),
        )
        .route(
            "/api/wake/{id}",
            route_post(|State(tv): State<Shared>| async move {
                let mut tv = tv.lock().expect("lock");
                tv.calls.push("wake".into());
                tv.alive = !tv.slow_receiver;
                axum::Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/api/off/{id}",
            route_post(|State(tv): State<Shared>| async move {
                let mut tv = tv.lock().expect("lock");
                tv.calls.push("off".into());
                if tv.refuse_off {
                    return (
                        StatusCode::CONFLICT,
                        axum::Json(json!({ "message": "The TV is showing something else." })),
                    );
                }
                (tv.alive, tv.confirmed) = (false, false);
                (StatusCode::OK, axum::Json(json!({ "ok": true })))
            }),
        )
        .with_state(tv.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, tv)
}

/// The Lounge TV's entry once its state is `state`.
async fn wait_for(h: &Harness, app: &Router, state: &str) -> Value {
    for _ in 0..100 {
        let display = list(h, app).await["displays"][0].clone();
        if display["state"] == state {
            return display;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never {state}: {}", list(h, app).await);
}

#[tokio::test]
async fn a_bridge_tv_wakes_shows_and_turns_off() {
    let (base, tv) = bridge().await;
    let (h, app) = setup(Some(&base), true);
    let listed = list(&h, &app).await;
    assert_eq!(listed["displays"].as_array().map(Vec::len), Some(1), "unusable entries are left out");
    let entry = &listed["displays"][0];
    assert_eq!(
        (&entry["id"], &entry["name"], &entry["canPower"], &entry["canEdit"], &entry["detail"]),
        (&json!("bridge-lounge"), &json!("Lounge TV"), &json!(true), &json!(false), &json!("Off"))
    );

    let show = "/api/displays/bridge-lounge/show";
    assert_eq!(owner(&h, &app, show, json!({ "url": picture(), "root": id(1) })).await.status, StatusCode::OK);
    wait_for(&h, &app, "sending").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let calls = tv.lock().expect("lock").calls.clone();
    assert_eq!((calls.len(), calls[1].as_str()), (2, "wake"));
    // The TV loads the item from the bridge's address, without a credential.
    let path = calls[0].strip_prefix("show http://192.0.2.10:8790").expect("bridge address");
    assert!(String::from_utf8(get(&app, path, &[]).await.bytes).expect("html").contains("<img"));
    tv.lock().expect("lock").confirmed = true;
    assert_eq!(wait_for(&h, &app, "displayed").await["detail"], "Displayed: a picture");

    // An awake TV is not woken again.
    owner(&h, &app, show, json!({ "url": "https://example.test/" })).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(tv.lock().expect("lock").calls.iter().filter(|c| *c == "wake").count(), 1);

    let off = "/api/displays/bridge-lounge/off";
    tv.lock().expect("lock").refuse_off = true;
    assert_eq!(owner(&h, &app, off, json!({})).await.status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let detail = list(&h, &app).await["displays"][0]["detail"].as_str().unwrap_or_default().to_string();
    assert!(detail.ends_with("The TV is showing something else."), "{detail}");
    tv.lock().expect("lock").refuse_off = false;
    owner(&h, &app, off, json!({})).await;
    assert_eq!(wait_for(&h, &app, "offline").await["detail"], "Off");
    assert_eq!(get(&app, path, &[]).await.status, StatusCode::OK);
    assert!(!String::from_utf8(get(&app, path, &[]).await.bytes).expect("html").contains("<img"), "ticket over");
}

#[tokio::test]
async fn a_woken_tv_stays_sending_until_its_receiver_calls_in() {
    let (base, tv) = bridge().await;
    let (h, app) = setup(Some(&base), true);
    tv.lock().expect("lock").slow_receiver = true;
    let show = "/api/displays/bridge-lounge/show";
    assert_eq!(owner(&h, &app, show, json!({ "url": picture(), "root": id(1) })).await.status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(tv.lock().expect("lock").calls.last().map(String::as_str), Some("wake"));
    let entry = list(&h, &app).await["displays"][0].clone();
    assert_eq!((&entry["state"], &entry["showing"]["title"]), (&json!("sending"), &json!("a picture")));
    {
        let mut tv = tv.lock().expect("lock");
        (tv.alive, tv.confirmed) = (true, true);
    }
    assert_eq!(wait_for(&h, &app, "displayed").await["detail"], "Displayed: a picture");
}

#[tokio::test]
async fn what_someone_else_put_on_a_bridge_tv_is_not_claimed() {
    let (base, tv) = bridge().await;
    let (h, app) = setup(Some(&base), false);
    *tv.lock().expect("lock") = Tv { cmd: Some("theirs".into()), alive: true, confirmed: true, ..Tv::default() };
    let entry = list(&h, &app).await["displays"][0].clone();
    assert_eq!((&entry["state"], &entry["showing"]["kind"]), (&json!("displayed"), &json!("other")));
}

#[tokio::test]
async fn a_bridge_that_is_down_says_so() {
    let (h, app) = setup(Some("http://127.0.0.1:9"), false);
    assert_eq!(list(&h, &app).await["displays"], json!([]));
    let reply = owner(&h, &app, "/api/displays/bridge-lounge/show", json!({ "url": "https://example.test/" })).await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    for bad in ["ftp://x", "http://x/path", "nonsense"] {
        assert!(Bridge::new(bad).is_err(), "{bad}");
    }
    let unknown = send(&app, request(Method::POST, "/api/displays/x/explode", &[], Some(&json!({})))).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn display_media_refuses_stored_svg_blobs() {
    use futures_util::future::BoxFuture;
    struct SvgPicture;
    impl MediaStore for SvgPicture {
        fn get<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Res<Option<Blob>>> {
            Box::pin(async { Ok(Some(Blob { bytes: b"<svg/>".to_vec(), content_type: "image/svg+xml".into() })) })
        }
    }
    let h = harness(FakeRelay { blob_refs: vec![(id(1), sha())], ..FakeRelay::default() });
    let mut state = h.state.clone();
    state.media = Some(Arc::new(SvgPicture));
    state.displays =
        Arc::new(Displays::new(h.state.config.state_dir().join("displays.json"), "https://hive/tv".into(), None));
    let app = router(state);
    let (token, code) = start(&app).await;
    let display = owner(&h, &app, "/api/displays", json!({ "code": code, "name": "TV" })).await.json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    beat(&app, &token, json!({})).await;
    let sent =
        owner(&h, &app, &format!("/api/displays/{display}/show"), json!({ "url": picture(), "root": id(1) })).await;
    assert_eq!(sent.status, StatusCode::OK, "{}", sent.error());
    let told = beat(&app, &token, json!({})).await.json();
    let page = get(&app, told["url"].as_str().unwrap(), &[]).await;
    let html = String::from_utf8(page.bytes).unwrap();
    let src = html.split("src=\"").nth(1).and_then(|s| s.split('"').next()).unwrap().to_string();
    let image = get(&app, &src, &[]).await;
    assert_eq!(image.status, StatusCode::NOT_FOUND, "stored SVG must be refused on display media");
}

#[tokio::test]
async fn pairing_limit_follows_peer_across_ports_and_ignores_untrusted_headers() {
    use axum::extract::ConnectInfo;
    use axum::Extension;
    use std::net::SocketAddr;

    let (_h, app) = setup(None, true);
    let path = "/api/displays/receiver/start";
    for (address, forwarded, status) in [
        ("192.0.2.1:1001", "192.0.2.5", StatusCode::OK),
        ("192.0.2.1:1002", "192.0.2.6", StatusCode::OK),
        ("192.0.2.1:1003", "192.0.2.7", StatusCode::TOO_MANY_REQUESTS),
        ("192.0.2.2:1001", "192.0.2.5", StatusCode::OK),
    ] {
        let peer: SocketAddr = address.parse().unwrap();
        let request_app = app.clone().layer(Extension(ConnectInfo(peer)));
        let reply = post(&request_app, path, &[("x-forwarded-for", forwarded)], &json!({})).await;
        assert_eq!(reply.status, status);
    }
}
