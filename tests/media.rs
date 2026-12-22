//! `GET /api/triage/media`: auth, thread scoping, and the bytes returned.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use common::*;
use futures_util::future::BoxFuture;
use hive_api::error::Res;
use hive_api::media::{Blob, MediaStore};
use hive_api::routes::router;

#[derive(Default)]
struct FakeMedia {
    blobs: HashMap<String, Blob>,
    asked: Mutex<Vec<String>>,
}

impl MediaStore for FakeMedia {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Res<Option<Blob>>> {
        Box::pin(async move {
            self.asked.lock().expect("lock").push(key.to_string());
            Ok(self.blobs.get(key).cloned())
        })
    }
}

fn sha() -> String {
    "cd".repeat(32)
}

fn png_url() -> String {
    format!("https://relay.example.test/media/{}.png", sha())
}

fn encoded(url: &str) -> String {
    url.replace(':', "%3A").replace('/', "%2F")
}

fn media_uri(root: u64, url: &str, thumb: bool) -> String {
    format!("/api/triage/media?root={}&url={}{}", id(root), encoded(url), if thumb { "&thumb=1" } else { "" })
}

/// A harness whose thread 1 references the PNG, with the blob and thumbnail stored.
async fn setup() -> (Harness, axum::Router, Arc<FakeMedia>) {
    let relay = FakeRelay { blob_refs: vec![(id(1), sha())], ..FakeRelay::default() };
    let h = harness(relay);
    let mut blobs = HashMap::new();
    blobs.insert(format!("{}.png", sha()), Blob { bytes: b"PNGDATA".to_vec(), content_type: "image/png".into() });
    blobs.insert(format!("{}.thumb.jpg", sha()), Blob { bytes: b"THUMB".to_vec(), content_type: String::new() });
    let media = Arc::new(FakeMedia { blobs, ..FakeMedia::default() });
    let app = router(h.state.clone().with_media(media.clone()));
    (h, app, media)
}

#[tokio::test]
async fn a_paired_device_gets_the_image_and_its_thumbnail() {
    let (h, app, media) = setup().await;
    for scope in ["view", "triage"] {
        let token = pair_device(&h, scope).await;
        let auth = format!("Device {token}");
        let full = get(&app, &media_uri(1, &png_url(), false), &[("authorization", &auth)]).await;
        assert_eq!(full.status, StatusCode::OK, "{}", full.error());
        assert_eq!(full.bytes, b"PNGDATA");
        assert_eq!(full.headers["content-type"], "image/png");
        assert_eq!(full.headers["cache-control"], "private, max-age=86400");
        let thumb = get(&app, &media_uri(1, &png_url(), true), &[("authorization", &auth)]).await;
        assert_eq!(thumb.status, StatusCode::OK, "{}", thumb.error());
        assert_eq!(thumb.bytes, b"THUMB");
        assert_eq!(thumb.headers["content-type"], "image/jpeg");
    }
    assert!(media.asked.lock().expect("lock").iter().all(|key| key.starts_with(&sha())));
}

#[tokio::test]
async fn the_owner_can_read_with_nip98() {
    let (h, app, _) = setup().await;
    let uri = media_uri(1, &png_url(), false);
    let auth = nostr_header(&h.owner, &uri, "GET", None);
    let reply = get(&app, &uri, &[("authorization", &auth)]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
}

#[tokio::test]
async fn no_credential_an_unknown_device_or_a_bearer_is_refused() {
    let (_h, app, media) = setup().await;
    let uri = media_uri(1, &png_url(), false);
    assert_eq!(get(&app, &uri, &[]).await.status, StatusCode::UNAUTHORIZED);
    let unknown = format!("Device {}", "9".repeat(64));
    assert_eq!(get(&app, &uri, &[("authorization", &unknown)]).await.status, StatusCode::UNAUTHORIZED);
    let bearer = format!("Bearer {}", "a".repeat(64));
    assert_eq!(get(&app, &uri, &[("authorization", &bearer)]).await.status, StatusCode::FORBIDDEN);
    assert!(media.asked.lock().expect("lock").is_empty(), "storage must not be touched before auth");
}

#[tokio::test]
async fn only_relay_media_referenced_by_that_thread_is_served() {
    let (h, app, media) = setup().await;
    let auth = format!("Device {}", pair_device(&h, "view").await);
    let headers = [("authorization", auth.as_str())];
    // Another thread does not reference the blob.
    assert_eq!(get(&app, &media_uri(2, &png_url(), false), &headers).await.status, StatusCode::NOT_FOUND);
    // Another host, a non-media path, a bad root.
    let other_host = format!("https://evil.example/media/{}.png", sha());
    assert_eq!(get(&app, &media_uri(1, &other_host, false), &headers).await.status, StatusCode::BAD_REQUEST);
    let not_media = format!("https://relay.example.test/events/{}.png", sha());
    assert_eq!(get(&app, &media_uri(1, &not_media, false), &headers).await.status, StatusCode::BAD_REQUEST);
    let bad_root = format!("/api/triage/media?root=xyz&url={}", encoded(&png_url()));
    assert_eq!(get(&app, &bad_root, &headers).await.status, StatusCode::BAD_REQUEST);
    // Referenced but missing in storage.
    let missing = format!("https://relay.example.test/media/{}.gif", sha());
    assert_eq!(get(&app, &media_uri(1, &missing, false), &headers).await.status, StatusCode::NOT_FOUND);
    assert!(!media.asked.lock().expect("lock").iter().any(|key| key.contains("evil")));
}

#[tokio::test]
async fn non_image_blobs_are_not_served() {
    let relay = FakeRelay { blob_refs: vec![(id(1), sha())], ..FakeRelay::default() };
    let h = harness(relay);
    let mut blobs = HashMap::new();
    blobs.insert(format!("{}.png", sha()), Blob { bytes: b"<html>".to_vec(), content_type: "text/html".into() });
    let app = router(h.state.clone().with_media(Arc::new(FakeMedia { blobs, ..FakeMedia::default() })));
    let auth = format!("Device {}", pair_device(&h, "view").await);
    let reply = get(&app, &media_uri(1, &png_url(), false), &[("authorization", &auth)]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn without_media_storage_configured_the_route_is_unavailable() {
    let relay = FakeRelay { blob_refs: vec![(id(1), sha())], ..FakeRelay::default() };
    let h = harness(relay);
    let auth = format!("Device {}", pair_device(&h, "view").await);
    let reply = get(&h.app, &media_uri(1, &png_url(), false), &[("authorization", &auth)]).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn imeta_tags_become_thread_event_images() {
    use hive_api::db::load::imeta_images;
    use serde_json::json;
    let tags = json!([
        ["imeta", format!("url {}", png_url()), "m image/png", "x abc"],
        ["imeta", "url https://relay.example.test/media/file.pdf", "m application/pdf"],
        ["imeta", "url https://relay.example.test/media/plain.JPG"],
        ["imeta", "url http://insecure.example/x.png"],
        ["imeta", format!("url {}", png_url()), "m image/png"]
    ]);
    assert_eq!(imeta_images(Some(&tags)), vec![png_url(), "https://relay.example.test/media/plain.JPG".to_string()]);
    assert!(imeta_images(None).is_empty());
}

#[tokio::test]
async fn a_stored_svg_is_not_served_as_an_image() {
    let relay = FakeRelay { blob_refs: vec![(id(1), sha())], ..FakeRelay::default() };
    let h = harness(relay);
    let blob = Blob { bytes: b"<svg onload='x()'/>".to_vec(), content_type: "image/svg+xml".into() };
    let media =
        Arc::new(FakeMedia { blobs: HashMap::from([(format!("{}.svg", sha()), blob)]), ..FakeMedia::default() });
    let app = router(h.state.clone().with_media(media));
    let uri = media_uri(1, &format!("https://relay.example.test/media/{}.svg", sha()), false);
    let auth = format!("Device {}", pair_device(&h, "view").await);
    assert_eq!(get(&app, &uri, &[("authorization", &auth)]).await.status, StatusCode::NOT_FOUND);
}
