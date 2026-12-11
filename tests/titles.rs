//! `GET /api/titles`: NIP-98, channel access, and the batch cap.
mod common;

use axum::http::StatusCode;
use common::*;
use hive_api::state_file::write_json_atomic;
use hive_api::titles::titles_path;
use serde_json::{json, Value};

fn channel(root: &str, kind: &str, visibility: &str, member: bool, relay_member: bool) -> Value {
    json!({
        "rootId": root,
        "channelId": CH_DEV,
        "channelType": kind,
        "visibility": visibility,
        "member": member,
        "relayMember": relay_member,
    })
}

fn title_entry(title: &str) -> Value {
    json!({"title": title, "count": 2, "at": "2026-10-11T00:00:00.000Z"})
}

async fn save_titles(h: &Harness, pairs: &[(&str, &str)]) {
    let mut titles = serde_json::Map::new();
    for (root, title) in pairs {
        titles.insert((*root).to_string(), title_entry(title));
    }
    write_json_atomic(&titles_path(&h.state), &json!({"titles": titles})).await.expect("titles.json");
}

fn uri(roots: &[&str]) -> String {
    let query = roots.iter().map(|root| format!("root={root}")).collect::<Vec<_>>().join("&");
    if query.is_empty() {
        "/api/titles".into()
    } else {
        format!("/api/titles?{query}")
    }
}

async fn signed_titles(h: &Harness, keys: &nostr::Keys, roots: &[&str]) -> Reply {
    let path = uri(roots);
    let auth = nostr_header(keys, &path, "GET", None);
    get(&h.app, &path, &[("authorization", &auth)]).await
}

#[tokio::test]
async fn an_unsigned_request_is_rejected() {
    let h = harness(FakeRelay::default());
    let reply = get(&h.app, &uri(&[&id(1)]), &[]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.error(), "sign this request (Authorization: Nostr)");
    let device = get(&h.app, &uri(&[&id(1)]), &[("authorization", "Device aaaa")]).await;
    assert_eq!(device.status, StatusCode::UNAUTHORIZED);
    assert_eq!(device.error(), reply.error());
}

#[tokio::test]
async fn a_non_member_cannot_see_a_private_channel_title() {
    let root = id(1);
    let h = harness(FakeRelay {
        title_channels: vec![channel(&root, "stream", "private", false, true)],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&root, "Private thread")]).await;
    let reply = signed_titles(&h, &h.owner, &[&root]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json(), json!({"titles": {}}));
}

#[tokio::test]
async fn a_non_participant_cannot_see_a_dm_title() {
    let root = id(2);
    let h = harness(FakeRelay {
        title_channels: vec![channel(&root, "dm", "private", false, true)],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&root, "Direct message")]).await;
    let reply = signed_titles(&h, &h.owner, &[&root]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json(), json!({"titles": {}}));
}

#[tokio::test]
async fn an_open_channel_title_is_visible_to_a_relay_member() {
    let root = id(3);
    let h = harness_requiring_auth_with(|_| FakeRelay {
        title_channels: vec![channel(&root, "stream", "open", false, true)],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&root, "Open thread")]).await;
    let agent = nostr::Keys::generate();
    let reply = signed_titles(&h, &agent, &[&root]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json()["titles"].as_object().map(serde_json::Map::len), Some(1));
    assert_eq!(reply.json()["titles"][&root]["title"], "Open thread");
    assert_eq!(reply.json()["titles"][&root]["channelId"], CH_DEV);
}

#[tokio::test]
async fn more_than_100_roots_is_rejected() {
    let h = harness(FakeRelay::default());
    let roots: Vec<String> = (0..101).map(id).collect();
    let refs: Vec<&str> = roots.iter().map(String::as_str).collect();
    let reply = signed_titles(&h, &h.owner, &refs).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.error(), "at most 100 thread roots");
    let hundred: Vec<String> = (0..100).map(id).collect();
    let hundred_refs: Vec<&str> = hundred.iter().map(String::as_str).collect();
    let ok = signed_titles(&h, &h.owner, &hundred_refs).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.error());
    assert_eq!(ok.json(), json!({"titles": {}}));
}

#[tokio::test]
async fn unknown_and_forbidden_roots_look_the_same() {
    let open = id(1);
    let private = id(2);
    let unknown = id(3);
    let h = harness(FakeRelay {
        title_channels: vec![
            channel(&open, "stream", "open", false, true),
            channel(&private, "forum", "private", false, true),
        ],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&open, "Visible"), (&private, "Hidden"), (&unknown, "Gone")]).await;
    let allowed = signed_titles(&h, &h.owner, &[&open]).await;
    let mixed = signed_titles(&h, &h.owner, &[&private, &unknown, &open]).await;
    let hidden = signed_titles(&h, &h.owner, &[&private, &unknown]).await;
    let missing = signed_titles(&h, &h.owner, &[&unknown]).await;
    assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.error());
    assert_eq!(mixed.status, allowed.status);
    assert_eq!(hidden.status, allowed.status);
    assert_eq!(missing.status, allowed.status);
    assert_eq!(mixed.json()["titles"], allowed.json()["titles"]);
    assert_eq!(hidden.json(), json!({"titles": {}}));
    assert_eq!(missing.json(), hidden.json());
    assert_eq!(mixed.json()["titles"][&open]["title"], "Visible");
    assert!(mixed.json()["titles"].get(&private).is_none());
    assert!(mixed.json()["titles"].get(&unknown).is_none());
}

#[tokio::test]
async fn a_private_member_and_a_dm_participant_can_see_their_titles() {
    let private = id(4);
    let dm = id(5);
    let h = harness(FakeRelay {
        title_channels: vec![
            channel(&private, "stream", "private", true, false),
            channel(&dm, "dm", "private", true, false),
        ],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&private, "Members only"), (&dm, "Just us")]).await;
    let reply = signed_titles(&h, &h.owner, &[&private, &dm]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json()["titles"][&private]["title"], "Members only");
    assert_eq!(reply.json()["titles"][&dm]["title"], "Just us");
}
