//! `GET /api/triage/drive*`: auth, thread scoping, tickets and ranges, against
//! a stand-in for Google.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get as route, post};
use axum::Router;
use common::*;
use hive_api::drive::{Drive, DriveSettings};
use hive_api::routes::router;
use serde_json::json;

const VIDEO: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz012345";
const PICTURE: &str = "1PictureAAAAAAAAAAAAAAAAAAAAAAAAA";
const UNSHARED: &str = "1UnsharedAAAAAAAAAAAAAAAAAAAAAAAA";
const BYTES: &[u8] = b"0123456789";

type Seen = Arc<Mutex<Vec<String>>>;

async fn file(
    State((seen, base)): State<(Seen, String)>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer google-token");
    let media = query.unwrap_or_default().contains("alt=media");
    seen.lock().expect("lock").push(format!("{id} {}", if media { "bytes" } else { "details" }));
    if id == UNSHARED {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !media {
        let mime = if id == VIDEO { "video/mp4" } else { "image/png" };
        let poster = format!("{base}/poster=s220");
        return axum::Json(json!({ "name": "Promo.mp4", "mimeType": mime, "size": "10", "thumbnailLink": poster }))
            .into_response();
    }
    match headers.get("range").map(|v| v.to_str().expect("range")) {
        Some("bytes=2-4") => {
            (StatusCode::PARTIAL_CONTENT, [("content-range", "bytes 2-4/10")], &BYTES[2..5]).into_response()
        }
        Some("bytes=99-") => (StatusCode::RANGE_NOT_SATISFIABLE, [("content-range", "bytes */10")]).into_response(),
        _ => BYTES.into_response(),
    }
}

async fn google() -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let seen = Seen::default();
    let app = Router::new()
        .route("/token", post(|| async { axum::Json(json!({ "access_token": "google-token", "expires_in": 3600 })) }))
        .route("/drive/v3/files/{id}", route(file))
        .route("/poster=s960", route(|| async { ([("content-type", "image/jpeg")], "JPEG") }))
        .with_state((seen.clone(), base.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, seen)
}

/// Thread 1 links the video, a picture and a file nobody shared.
async fn setup(require_auth: bool) -> (Harness, Router, Seen) {
    let refs = [VIDEO, PICTURE, UNSHARED].map(|file| (id(1), file.to_string())).to_vec();
    let h = harness(FakeRelay { blob_refs: refs, ..FakeRelay::default() });
    let (base, seen) = google().await;
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("sa.json");
    let account = json!({
        "project_id": "p",
        "client_email": "hive@p.example",
        "private_key": include_str!("fixtures/fcm_test_key.pem"),
        "token_uri": format!("{base}/token"),
    });
    std::fs::write(&path, account.to_string()).expect("write");
    let drive = Drive::with_api(&DriveSettings { service_account_file: path }, &base).expect("drive");
    let mut state = h.state.clone();
    state.drive = Some(Arc::new(drive));
    if require_auth {
        let mut config = (*state.config).clone();
        config.require_auth = true;
        state.config = Arc::new(config);
    }
    (h, router(state), seen)
}

fn uri(path: &str, root: u64, file: &str) -> String {
    let link = format!("https%3A%2F%2Fdrive.google.com%2Ffile%2Fd%2F{file}%2Fview");
    format!("/api/triage/drive{path}?root={}&url={link}", id(root))
}

#[tokio::test]
async fn a_paired_device_plays_a_linked_video_with_ranges() {
    // Also with sign-in required: the ticket alone must be enough to play.
    for require_auth in [false, true] {
        let (h, app, _) = setup(require_auth).await;
        let auth = format!("Device {}", pair_device(&h, "view").await);
        let reply = get(&app, &uri("", 1, VIDEO), &[("authorization", &auth)]).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
        let info: serde_json::Value = serde_json::from_slice(&reply.bytes).expect("json");
        assert_eq!(
            (&info["name"], &info["mimeType"], &info["size"]),
            (&json!("Promo.mp4"), &json!("video/mp4"), &json!(10))
        );
        let stream = info["stream"].as_str().expect("stream");

        let full = get(&app, stream, &[]).await;
        assert_eq!((full.status, full.bytes.as_slice()), (StatusCode::OK, BYTES));
        assert_eq!(full.headers["content-type"], "video/mp4");
        assert_eq!(full.headers["accept-ranges"], "bytes");
        assert_eq!(full.headers["content-length"], "10");
        let part = get(&app, stream, &[("range", "bytes=2-4")]).await;
        assert_eq!((part.status, part.bytes.as_slice()), (StatusCode::PARTIAL_CONTENT, b"234".as_slice()));
        assert_eq!(part.headers["content-range"], "bytes 2-4/10");
        assert_eq!(part.headers["content-security-policy"], "default-src 'none'; sandbox");
        let past = get(&app, stream, &[("range", "bytes=99-")]).await;
        assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);

        let poster = get(&app, &uri("/poster", 1, VIDEO), &[("authorization", &auth)]).await;
        assert_eq!((poster.status, poster.bytes.as_slice()), (StatusCode::OK, b"JPEG".as_slice()));
        assert_eq!(poster.headers["content-security-policy"], "default-src 'none'; sandbox");
    }
}

#[tokio::test]
async fn nothing_reaches_google_without_a_credential_and_a_link_in_the_thread() {
    let (h, app, seen) = setup(false).await;
    for path in ["", "/poster"] {
        assert_eq!(get(&app, &uri(path, 1, VIDEO), &[]).await.status, StatusCode::UNAUTHORIZED);
        let bearer = format!("Bearer {}", "a".repeat(64));
        let refused = get(&app, &uri(path, 1, VIDEO), &[("authorization", &bearer)]).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        let auth = format!("Device {}", pair_device(&h, "view").await);
        let other_thread = get(&app, &uri(path, 2, VIDEO), &[("authorization", &auth)]).await;
        assert_eq!(other_thread.status, StatusCode::NOT_FOUND);
        let not_drive = format!("/api/triage/drive{path}?root={}&url=https%3A%2F%2Fevil.example%2F", id(1));
        assert_eq!(get(&app, &not_drive, &[("authorization", &auth)]).await.status, StatusCode::BAD_REQUEST);
    }
    let guess = format!("/api/triage/drive/stream/{}", "0".repeat(64));
    assert_eq!(get(&app, &guess, &[]).await.status, StatusCode::NOT_FOUND);
    assert!(seen.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn other_files_and_unshared_videos_are_not_served() {
    let (h, app, seen) = setup(false).await;
    let auth = format!("Device {}", pair_device(&h, "view").await);
    for file in [PICTURE, UNSHARED] {
        assert_eq!(get(&app, &uri("", 1, file), &[("authorization", &auth)]).await.status, StatusCode::NOT_FOUND);
    }
    assert!(!seen.lock().expect("lock").iter().any(|s| s.ends_with("bytes")));
}

#[tokio::test]
async fn off_unless_configured() {
    let h = harness(FakeRelay { blob_refs: vec![(id(1), VIDEO.into())], ..FakeRelay::default() });
    let app = router(h.state.clone());
    let auth = format!("Device {}", pair_device(&h, "view").await);
    let reply = get(&app, &uri("", 1, VIDEO), &[("authorization", &auth)]).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn svg_drive_posters_are_refused() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let base_clone = base.clone();
    let fake_google = Router::new()
        .route("/token", post(|| async { axum::Json(json!({ "access_token": "google-token", "expires_in": 3600 })) }))
        .route(
            "/drive/v3/files/{id}",
            route(move || {
                let poster = format!("{base_clone}/poster=s220");
                async move {
                    axum::Json(json!({
                        "name": "Promo.mp4",
                        "mimeType": "video/mp4",
                        "size": "10",
                        "thumbnailLink": poster
                    }))
                }
            }),
        )
        .route("/poster=s960", route(|| async { ([("content-type", "image/svg+xml")], "<svg onload=alert(1)/>") }));
    tokio::spawn(async move { axum::serve(listener, fake_google).await });

    let dir = tempfile::tempdir().expect("tempdir");
    let key = dir.path().join("sa.json");
    let account = json!({
        "project_id": "p",
        "client_email": "hive@p.example",
        "private_key": include_str!("fixtures/fcm_test_key.pem"),
        "token_uri": format!("{base}/token"),
    });
    std::fs::write(&key, account.to_string()).expect("sa");
    let drive = Arc::new(Drive::with_api(&DriveSettings { service_account_file: key }, &base).expect("drive"));
    let h = harness(FakeRelay { blob_refs: vec![(id(1), VIDEO.into())], ..FakeRelay::default() });
    let mut state = h.state.clone();
    state.drive = Some(drive);
    let app = router(state);
    let device = pair_device(&h, "view").await;
    let reply = get(&app, &uri("/poster", 1, VIDEO), &[("authorization", &format!("Device {device}"))]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "SVG poster must not be served");
}
