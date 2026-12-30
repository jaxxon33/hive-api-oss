//! `GET /api/titles`: NIP-98, channel access, the batch cap, and thread status.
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

const FAR_FUTURE: &str = "2999-01-01T00:00:00.000Z";

/// Save the owner's marks as `triage.json`.
async fn save_marks(h: &Harness, marks: Value) {
    let mut store = json!({"revision": 1});
    store.as_object_mut().expect("store").extend(marks.as_object().expect("marks").clone());
    write_json_atomic(&h.state.config.triage_store_path(), &store).await.expect("triage.json");
}

/// A settle bookmark through the last event of `fact_row(root, …)`.
fn settled_through(root: u64) -> Value {
    json!({
        "upTo": id(root + 1000),
        "upToAt": "2026-10-02T00:10:00.000Z",
        "at": "2026-10-02T00:11:00.000Z",
    })
}

/// A harness with titles and open-channel access for roots `1..=facts.len()`.
async fn harness_with_facts(facts: impl FnOnce(&str) -> Vec<Value>) -> Harness {
    let mut roots = Vec::new();
    let h = harness_with(|owner| {
        let facts = facts(owner);
        roots = (1..=facts.len() as u64).map(id).collect();
        let title_channels = roots.iter().map(|root| channel(root, "stream", "open", false, true)).collect();
        FakeRelay { facts, title_channels, ..FakeRelay::default() }
    });
    let titles: Vec<(&str, &str)> = roots.iter().map(|root| (root.as_str(), "A title")).collect();
    save_titles(&h, &titles).await;
    h
}

#[tokio::test]
async fn each_status_is_reported_with_its_settle_time() {
    let h = harness_with_facts(|owner| {
        let unasked = json!({"mentionLastId": null, "mentionLastAt": null, "mentionTail": null});
        vec![
            fact_row(1, CH_DEV, "dev", owner, json!({})),
            fact_row(2, CH_DEV, "dev", owner, json!({})),
            fact_row(3, CH_DEV, "dev", owner, unasked),
            fact_row(4, CH_DEV, "dev", owner, json!({})),
        ]
    })
    .await;
    save_marks(
        &h,
        json!({
            "settled": {id(1): settled_through(1)},
            "snoozed": {id(4): {"until": FAR_FUTURE, "at": "2026-10-02T00:11:00.000Z"}},
        }),
    )
    .await;
    let agent = nostr::Keys::generate();
    let reply = signed_titles(&h, &agent, &[&id(1), &id(2), &id(3), &id(4)]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let titles = &reply.json()["titles"];
    let entry = |status: &str, settled_at: Value| json!({"title": "A title", "channelId": CH_DEV, "status": status, "settledAt": settled_at});
    assert_eq!(titles[id(1)], entry("settled", json!("2026-10-02T00:11:00.000Z")));
    assert_eq!(titles[id(2)], entry("needs_you", Value::Null));
    assert_eq!(titles[id(3)], entry("in_flight", Value::Null));
    assert_eq!(titles[id(4)], entry("snoozed", Value::Null));
}

#[tokio::test]
async fn a_thread_settled_long_ago_is_still_settled_here() {
    // The fixture is from 2026-10-02 and this runs on the real clock, so the
    // thread is past triage's seven-day cutoff.
    let h = harness_with_facts(|owner| vec![fact_row(1, CH_DEV, "dev", owner, json!({}))]).await;
    save_marks(&h, json!({"settled": {id(1): settled_through(1)}})).await;
    let triage = get(&h.app, "/api/triage", &[]).await;
    assert_eq!(triage.status, StatusCode::OK, "{}", triage.error());
    assert_eq!(triage.json()["threads"], json!([]), "triage drops it");
    let reply = signed_titles(&h, &h.owner, &[&id(1)]).await;
    assert_eq!(reply.json()["titles"][id(1)]["status"], "settled");
}

#[tokio::test]
async fn a_settled_thread_the_owner_posts_in_is_not_settled() {
    let h = harness_with_facts(|owner| {
        let owner_posted = json!({
            "lastId": id(2001), "lastAt": "2026-10-03T00:00:00+00:00", "lastPubkey": owner,
            "lastContent": "One more thing", "ownerLastAt": "2026-10-03T00:00:00+00:00"
        });
        // Newer activity from someone else that does not mention the owner.
        let agent_posted = json!({"lastId": id(2002), "lastAt": "2026-10-03T00:00:00+00:00"});
        vec![fact_row(1, CH_DEV, "dev", owner, owner_posted), fact_row(2, CH_DEV, "dev", owner, agent_posted)]
    })
    .await;
    save_marks(&h, json!({"settled": {id(1): settled_through(1), id(2): settled_through(2)}})).await;
    let reply = signed_titles(&h, &h.owner, &[&id(1), &id(2)]).await;
    let titles = &reply.json()["titles"];
    assert_eq!(titles[id(1)]["status"], "in_flight");
    assert_eq!(titles[id(1)]["settledAt"], "2026-10-02T00:11:00.000Z", "the last settle time stays");
    assert_eq!(titles[id(2)]["status"], "settled");
}

#[tokio::test]
async fn a_thread_triage_does_not_track_has_a_null_status() {
    // Root 1 has no triage row (archived channel, or not readable by the
    // owner). Root 2 only has one for another channel, from a stray reply.
    let h = harness_with(|owner| FakeRelay {
        facts: vec![fact_row(2, CH_INFRA, "infra", owner, json!({}))],
        title_channels: vec![
            channel(&id(1), "stream", "open", false, true),
            channel(&id(2), "stream", "open", false, true),
        ],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&id(1), "A title"), (&id(2), "A title")]).await;
    let reply = signed_titles(&h, &h.owner, &[&id(1), &id(2)]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let untracked = json!({"title": "A title", "channelId": CH_DEV, "status": null, "settledAt": null});
    assert_eq!(reply.json()["titles"], json!({id(1): untracked, id(2): untracked}));
}

#[tokio::test]
async fn an_unreadable_thread_reveals_no_status() {
    let h = harness_with(|owner| FakeRelay {
        facts: vec![fact_row(1, CH_DEV, "dev", owner, json!({}))],
        title_channels: vec![channel(&id(1), "stream", "private", false, true)],
        ..FakeRelay::default()
    });
    save_titles(&h, &[(&id(1), "Private thread")]).await;
    save_marks(&h, json!({"settled": {id(1): settled_through(1)}})).await;
    let reply = signed_titles(&h, &nostr::Keys::generate(), &[&id(1)]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json(), json!({"titles": {}}));
}
