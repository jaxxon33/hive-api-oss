//! Router tests: status codes, auth gates and JSON golden bodies, driven with
//! `tower::ServiceExt::oneshot` against a fake relay reader.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CSRF: [(&str, &str); 1] = [("x-buzz-triage", "1")];

fn relay_with_threads(owner: &str) -> FakeRelay {
    FakeRelay {
        facts: vec![
            fact_row(1, CH_DEV, "dev", owner, json!({})),
            // In flight: the owner spoke last, long before the Status-line rollout.
            fact_row(
                2,
                CH_INFRA,
                "infra",
                owner,
                json!({
                    "rootAt": "2026-09-01T00:00:00+00:00", "lastAt": "2026-09-01T00:10:00+00:00",
                    "ownerLastAt": "2026-09-01T00:10:00+00:00", "lastPubkey": owner,
                    "mentionLastId": null, "mentionLastAt": null, "mentionTail": null,
                    "lastContent": "on it", "rootContent": "infra work"
                }),
            ),
        ],
        empty: vec![json!({
            "channelId": CH_EMPTY, "channelName": "fresh", "channelType": "stream",
            "createdAt": "2026-09-20T01:02:03.456+00:00"
        })],
        profiles: vec![("aa".repeat(32), r#"{"display_name":"Fizz"}"#.into())],
        versions: vec![
            json!({"root": id(1), "lastId": id(1001), "lastAt": "2026-10-02T00:10:00+00:00", "n": 3, "clipped": false}),
        ],
        events: vec![
            json!({"id": id(1), "pubkey": owner, "createdAt": "2026-10-02T00:00:00+00:00", "content": "root text",
                   "mentionsOwner": false, "clipped": false, "total": 2}),
            json!({"id": id(1001), "pubkey": "aa".repeat(32), "createdAt": "2026-10-02T00:10:00+00:00", "content": "Merged.",
                   "mentionsOwner": true, "clipped": false, "total": 2}),
        ],
        members: vec![
            (owner.to_uppercase(), "owner".into(), Some("2026-09-01 00:00:00.123456+00".into())),
            ("aa".repeat(32), "bot".into(), None),
            ("bb".repeat(32), "member".into(), Some("2026-09-02 10:00:00+00".into())),
        ],
        blob_refs: Vec::new(),
        working: Vec::new(),
        ..FakeRelay::default()
    }
}

fn h() -> Harness {
    harness_with(relay_with_threads)
}

// These write tests need a recent thread: settled history is intentionally aged out.
fn recent_h() -> Harness {
    harness_with(|owner| {
        let mut relay = relay_with_threads(owner);
        let now = hive_api::jstime::iso_ms(hive_api::jstime::now_ms());
        relay.facts[0]["lastAt"] = json!(now);
        relay.versions[0]["lastAt"] = json!(now);
        relay
    })
}

fn without_generated_at(mut value: Value) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.remove("generatedAt");
    }
    value
}

fn thread_status(payload: &Value, root: u64) -> Value {
    payload["threads"]
        .as_array()
        .and_then(|threads| threads.iter().find(|t| t["rootId"] == json!(id(root))))
        .map_or(Value::Null, |t| t["status"].clone())
}

fn assert_json(actual: &Value, expected: &Value) {
    assert_eq!(actual, expected, "\nactual:   {actual}\nexpected: {expected}");
}

// ---- simple endpoints ---------------------------------------------------------

#[tokio::test]
async fn version_reports_the_crate_version_and_a_commit_string() {
    let h = h();
    let reply = get(&h.app, "/api/version", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["version"], json!(env!("CARGO_PKG_VERSION")));
    assert!(body["commit"].is_string());
    assert_eq!(body.as_object().map(|m| m.len()), Some(2));
}

#[tokio::test]
async fn chat_config_reports_an_unconfigured_usage_feed_without_key_material() {
    let h = h();
    let reply = get(&h.app, "/api/chat/config", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_json(
        &reply.json(),
        &json!({
            "ownerPubkey": h.owner.public_key().to_hex(),
            "nip98EventsUrl": "https://relay.example.test/events",
            "relayUrl": "wss://relay.example.test",
            "mediaHost": "relay.example.test",
            "ownerAliases": [],
            "coreAgents": [],
            "usageConfigured": false,
        }),
    );
    let text = String::from_utf8_lossy(&reply.bytes).to_lowercase();
    assert!(!text.contains("secret") && !text.contains("nsec") && !text.contains("private"));
}

#[tokio::test]
async fn chat_config_advertises_a_configured_usage_feed_without_disclosing_it() {
    let h = harness_with_usage_source();
    let reply = get(&h.app, "/api/chat/config", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["usageConfigured"], json!(true));
    let text = String::from_utf8_lossy(&reply.bytes);
    assert!(!text.contains("feed.example.test") && !text.contains("fixture-feed-token"));
}

#[tokio::test]
async fn members_match_channel_member_with_labels_and_text_timestamps() {
    let h = h();
    let reply = get(&h.app, &format!("/api/channels/{CH_DEV}/members"), &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_json(
        &reply.json(),
        &json!({"members": [
            {"pubkey": h.owner.public_key().to_hex(), "role": "owner", "label": "Owner", "joinedAt": "2026-09-01 00:00:00.123456+00"},
            {"pubkey": "aa".repeat(32), "role": "bot", "label": "Fizz", "joinedAt": null},
            {"pubkey": "bb".repeat(32), "role": "member", "label": null, "joinedAt": "2026-09-02 10:00:00+00"},
        ]}),
    );
    let bad = get(&h.app, "/api/channels/not-a-uuid/members", &[]).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad.error(), "invalid uuid");
    // Publishing membership changes is out of scope: the phones post to the relay.
    let post = post(&h.app, &format!("/api/channels/{CH_DEV}/members"), &CSRF, &json!({})).await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn agents_list_reads_env_files_and_degrades_without_systemd() {
    let h = h();
    let dir = &h.state.config.agents_dir;
    std::fs::create_dir_all(dir).expect("agents dir");
    let pubkey = "cd".repeat(32);
    std::fs::write(
        dir.join("buzz-acp-fizz.env"),
        format!(
            "BUZZ_ACP_PUBKEY={pubkey}\nBUZZ_ACP_DISPLAY_NAME=Fizz\nBUZZ_ACP_AGENT_COMMAND=/h/buzz-agent\n\
             BUZZ_AGENT_PROVIDER=openrouter\nOPENROUTER_MODEL=x/y:free\nOPENROUTER_API_KEY=sk-or-v1-supersecret\n\
             BUZZ_ACP_RESPOND_TO=nobody\n"
        ),
    )
    .expect("write env");
    std::fs::write(dir.join("not-an-agent.txt"), "x").expect("write other");
    let reply = get(&h.app, "/api/agents", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    let agents = reply.json()["agents"].clone();
    let agent = &agents[0];
    assert_eq!(agents.as_array().map(Vec::len), Some(1));
    // Same keys, with the camelCase and null/number types of AgentStatus.
    let mut keys: Vec<&str> = agent.as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "activeState",
            "archived",
            "backend",
            "baseUrl",
            "displayName",
            "hasApiKey",
            "isActive",
            "mainPid",
            "model",
            "modelEditable",
            "name",
            "profileName",
            "provider",
            "providerEditable",
            "pubkey",
            "respondTo",
            "respondToAllowlist",
            "restartable",
            "subState",
            "unit"
        ]
    );
    for (key, want) in [
        ("archived", json!(false)),
        ("name", json!("fizz")),
        ("displayName", json!("Fizz")),
        ("unit", json!("buzz-acp@fizz")),
        ("pubkey", json!(pubkey)),
        ("profileName", json!(null)),
        ("backend", json!("buzz-agent")),
        ("model", json!("x/y:free")),
        ("modelEditable", json!(true)),
        ("provider", json!("openrouter")),
        ("providerEditable", json!(true)),
        ("hasApiKey", json!(true)),
        ("baseUrl", json!("https://openrouter.ai/api/v1")),
        ("respondTo", json!("nobody")),
        ("respondToAllowlist", json!([])),
        ("mainPid", json!(null)),
        ("isActive", json!(false)),
        ("restartable", json!(false)),
    ] {
        assert_eq!(&agent[key], &want, "{key}");
    }
    // systemd is not reachable in the test environment: the unit shows as an error, not a crash.
    assert!(agent["activeState"] == "error" || agent["activeState"].is_string());
    assert!(!String::from_utf8_lossy(&reply.bytes).contains("supersecret"), "the API key never leaves");
    // Create/lifecycle is out of scope.
    let create = post(&h.app, "/api/agents", &CSRF, &json!({"name": "x"})).await;
    assert_eq!(create.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn gx10_without_a_configured_service_is_an_unavailable_result() {
    let h = h();
    let reply = get(&h.app, "/api/gx10/system", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["ok"], json!(false));
    assert_eq!(body["stale"], json!(true));
    assert_eq!(body["cpuPercent"], json!(null));
    assert_eq!(body["collectedAt"], json!(null));
    assert!(body["error"].is_string());
}

// ---- triage reads ---------------------------------------------------------------

#[tokio::test]
async fn triage_full_payload_golden_includes_the_empty_project() {
    let h = h();
    let owner = h.owner.public_key().to_hex();
    let reply = get(&h.app, "/api/triage", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["cache-control"], "no-store");
    assert_eq!(reply.headers["content-type"], "application/json");
    assert_eq!(reply.headers["vary"], "Accept-Encoding");
    assert!(reply.headers.get("content-encoding").is_none());
    let body = reply.json();
    assert!(body["generatedAt"].as_str().is_some_and(|s| s.len() == 24 && s.ends_with('Z')));
    let thread_a = json!({
        "rootId": id(1), "channelId": CH_DEV, "channelName": "dev", "channelType": "stream",
        "rootAt": "2026-10-02T00:00:00+00:00", "rootSnippet": "root text", "rootPubkey": owner,
        "lastId": id(1001), "lastAt": "2026-10-02T00:10:00+00:00", "lastPubkey": "aa".repeat(32),
        "lastSnippet": "Merged. Status: done", "ownerLastAt": "2026-10-02T00:05:00+00:00",
        "mentionLastId": id(1001), "mentionLastAt": "2026-10-02T00:10:00+00:00",
        "reportKind": "done", "openAsk": null, "assignees": [], "assigneeDoneAt": null, "count": 3,
        "status": "needs_you", "warm": false, "lastLabel": "Fizz", "rootLabel": "Owner",
        "assigneeLabels": [], "priority": "normal", "settledAt": null, "snoozeUntil": null,
        "pinned": false, "followUp": null, "waiting": null, "proposal": null
    });
    let thread_b = json!({
        "rootId": id(2), "channelId": CH_INFRA, "channelName": "infra", "channelType": "stream",
        "rootAt": "2026-09-01T00:00:00+00:00", "rootSnippet": "infra work", "rootPubkey": owner,
        "lastId": id(1002), "lastAt": "2026-09-01T00:10:00+00:00", "lastPubkey": owner,
        "lastSnippet": "on it", "ownerLastAt": "2026-09-01T00:10:00+00:00",
        "mentionLastId": null, "mentionLastAt": null,
        "reportKind": null, "openAsk": null, "assignees": [], "assigneeDoneAt": null, "count": 3,
        "status": "in_flight", "warm": false, "lastLabel": "Owner", "rootLabel": "Owner",
        "assigneeLabels": [], "priority": "normal", "settledAt": null, "snoozeUntil": null,
        "pinned": false, "followUp": null, "waiting": null, "proposal": null
    });
    assert_json(
        &without_generated_at(body),
        &json!({
            "revision": 0,
            "needsYou": 1,
            "counts": {"decisions": 0, "done": 1, "unclassified": 0, "pinned": 0, "waiting": 0, "seedsDue": 0, "suggestedSettles": 0},
            "threads": [thread_a, thread_b],
            "channels": [
                {"channelId": CH_DEV, "channelName": "dev", "channelType": "stream", "status": "needs_you", "priority": "normal",
                 "counts": {"needs_you": 1, "in_flight": 0, "snoozed": 0, "settled": 0}, "lastAt": "2026-10-02T00:10:00+00:00"},
                {"channelId": CH_INFRA, "channelName": "infra", "channelType": "stream", "status": "in_flight", "priority": "normal",
                 "counts": {"needs_you": 0, "in_flight": 1, "snoozed": 0, "settled": 0}, "lastAt": "2026-09-01T00:10:00+00:00"},
                {"channelId": CH_EMPTY, "channelName": "fresh", "channelType": "stream", "status": "settled", "priority": "normal",
                 "counts": {"needs_you": 0, "in_flight": 0, "snoozed": 0, "settled": 0}, "lastAt": "2026-09-20T01:02:03.456+00:00"},
            ],
            "seeds": [],
        }),
    );
}

#[tokio::test]
async fn triage_summary_compact_and_gzip() {
    let h = h();
    let summary = get(&h.app, "/api/triage?summary=1", &[]).await.json();
    assert_eq!(summary.as_object().map(|m| m.len()), Some(3));
    assert_eq!(summary["needsYou"], json!(1));
    assert_eq!(summary["revision"], json!(0));
    assert!(summary["generatedAt"].is_string());
    // An empty `summary` value is falsy in buzz-ui, so it returns the full payload.
    let full = get(&h.app, "/api/triage?summary=", &[]).await.json();
    assert!(full["threads"].is_array());
    let compact = get(&h.app, "/api/triage?view=compact", &[]).await.json();
    assert_eq!(compact["channels"].as_array().map(Vec::len), Some(3));
    assert!(compact["threads"].as_array().is_some_and(|t| t.iter().all(|th| th["status"] != "settled")));
    let zipped = get(&h.app, "/api/triage", &[("accept-encoding", "br, gzip")]).await;
    assert_eq!(zipped.headers["content-encoding"], "gzip");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&zipped.bytes[..]), &mut text).expect("gunzip");
    let plain: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(plain["needsYou"], json!(1));
}

#[tokio::test]
async fn thread_endpoint_returns_events_total_and_truncated() {
    let h = h();
    let reply = get(&h.app, &format!("/api/triage/thread?root={}", id(1)), &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["cache-control"], "no-store");
    let owner = h.owner.public_key().to_hex();
    assert_json(
        &reply.json(),
        &json!({
            "ownerPubkey": owner,
            "events": [
                {"id": id(1), "pubkey": owner, "label": "Owner", "createdAt": "2026-10-02T00:00:00+00:00", "content": "root text", "mentionsOwner": false, "clipped": false},
                {"id": id(1001), "pubkey": "aa".repeat(32), "label": "Fizz", "createdAt": "2026-10-02T00:10:00+00:00", "content": "Merged.", "mentionsOwner": true, "clipped": false},
            ],
            "total": 2,
            "truncated": false,
            "items": [
                {"kind": "message", "eventId": id(1)},
                {"kind": "message", "eventId": id(1001)},
            ],
        }),
    );
}

#[tokio::test]
async fn search_rejects_a_bad_root_and_short_queries_match_nothing() {
    let h = h();
    let short = get(&h.app, "/api/search?q=a", &[]).await;
    assert_eq!(short.status, StatusCode::OK);
    assert_eq!(short.headers["cache-control"], "no-store");
    assert_eq!(short.json()["items"], json!([]));
    let bad = get(&h.app, "/api/search?q=hello&root=nope", &[]).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let focus = get(&h.app, &format!("/api/triage/thread?root={}&focus=zz", id(1)), &[]).await;
    assert_eq!(focus.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn search_endpoint_centers_char_800_and_clipped_excerpts() {
    let long_body = format!("{}yellowfin {}", "word ".repeat(160), "tail ".repeat(60));
    assert_eq!(long_body.chars().position(|c| c == 'y'), Some(800));
    let h = harness_with(|owner| {
        let mut relay = relay_with_threads(owner);
        relay.search = vec![
            json!({
                "eventId": id(201),
                "rootId": id(1),
                "channelId": CH_DEV,
                "channelName": "dev",
                "pubkey": owner,
                "createdAt": "2026-10-02T00:11:00+00:00",
                "content": long_body,
                "clipped": false
            }),
            json!({
                "eventId": id(202),
                "rootId": id(1),
                "channelId": CH_DEV,
                "channelName": "dev",
                "pubkey": owner,
                "createdAt": "2026-10-02T00:10:00+00:00",
                "content": "deep yellowfin headline excerpt",
                "clipped": true
            }),
        ];
        relay
    });
    let reply = get(&h.app, "/api/search?q=yellowfin", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    let items = reply.json()["items"].as_array().cloned().unwrap();
    assert_eq!(items.len(), 2);
    let s0 = items[0]["snippet"].as_str().unwrap();
    assert!(s0.contains("yellowfin"), "char-800 match must be visible: {s0}");
    assert!(s0.starts_with('\u{2026}') && s0.ends_with('\u{2026}'), "expected ellipses: {s0}");
    let s1 = items[1]["snippet"].as_str().unwrap();
    assert_eq!(s1, "\u{2026}deep yellowfin headline excerpt\u{2026}");
}

// ---- triage writes: CSRF and auth gates -------------------------------------------

fn settle_body() -> Value {
    json!({"action": "settle", "items": [{"rootId": id(1), "upTo": id(1001), "upToAt": "2026-10-02T00:10:00+00:00"}]})
}

#[tokio::test]
async fn a_write_without_the_csrf_header_is_refused() {
    let h = h();
    let reply = post(&h.app, "/api/triage", &[], &settle_body()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.error(), "cross-site triage write refused");
    let cross = post(
        &h.app,
        "/api/triage",
        &[("x-buzz-triage", "1"), ("host", "a:1"), ("origin", "https://evil.example")],
        &settle_body(),
    )
    .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn bad_bodies_are_400_before_auth() {
    let h = h();
    let reply = post(&h.app, "/api/triage", &[], &json!({"action": "nope"})).await;
    assert_eq!((reply.status, reply.error().as_str()), (StatusCode::BAD_REQUEST, "unknown action"));
    let not_json =
        send(&h.app, Request::builder().method(Method::POST).uri("/api/triage").body(Body::from("{")).expect("req"))
            .await;
    assert_eq!(not_json.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_ordinary_write_works_with_the_csrf_header_and_persists() {
    let h = recent_h();
    let reply = post(&h.app, "/api/triage", &CSRF, &settle_body()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let body = reply.json();
    assert_eq!(body["revision"], json!(1));
    assert_eq!(thread_status(&body, 1), json!("settled"));
    assert_eq!(body["needsYou"], json!(0));
    let on_disk: Value =
        serde_json::from_slice(&std::fs::read(h.state.config.triage_store_path()).expect("file")).expect("json");
    assert_eq!(on_disk["settled"][id(1)]["upTo"], json!(id(1001)));
    assert!(body.get("refused").is_none());
}

#[tokio::test]
async fn bearer_credentials_are_refused_outside_proposals() {
    let h = h();
    let bearer = format!("Bearer {}", "c".repeat(64));
    let reply =
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &bearer)], &settle_body()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.error(), "proposal credentials cannot change triage state");
    // Bearer is not accepted on the owner-only endpoints either.
    for (method, uri) in
        [(Method::GET, "/api/auth/devices"), (Method::POST, "/api/auth/devices"), (Method::PUT, "/api/auth/session")]
    {
        let r = send(
            &h.app,
            request(
                method.clone(),
                uri,
                &[("x-buzz-triage", "1"), ("authorization", &bearer)],
                Some(&json!({"action": "revoke", "id": "x"})),
            ),
        )
        .await;
        assert!(
            r.status == StatusCode::UNAUTHORIZED || r.status == StatusCode::FORBIDDEN,
            "{method} {uri} -> {}",
            r.status
        );
    }
}

#[tokio::test]
async fn device_scopes_view_versus_triage() {
    let h = h();
    let view = pair_device(&h, "view").await;
    let triage = pair_device(&h, "triage").await;
    assert_eq!((view.len(), triage.len()), (64, 64));
    let view_auth = format!("Device {view}");
    let triage_auth = format!("Device {triage}");
    // View-only device: reads work, writes are refused.
    assert_eq!(get(&h.app, "/api/triage?summary=1", &[("authorization", &view_auth)]).await.status, StatusCode::OK);
    let refused =
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &view_auth)], &settle_body()).await;
    assert_eq!((refused.status, refused.error().as_str()), (StatusCode::FORBIDDEN, "this device is view-only"));
    // Triage device: settle/snooze/wake pass; other actions do not.
    let ok =
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &triage_auth)], &settle_body()).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.error());
    let snooze = json!({"action": "snooze", "rootIds": [id(2)], "preset": "pool"});
    assert_eq!(
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &triage_auth)], &snooze).await.status,
        StatusCode::OK
    );
    let wake = json!({"action": "wake", "rootIds": [id(2)]});
    assert_eq!(
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &triage_auth)], &wake).await.status,
        StatusCode::OK
    );
    // A triage device can also wake a settled thread (id(1) was settled above).
    let wake_settled = json!({"action": "wake", "rootIds": [id(1)]});
    assert_eq!(
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &triage_auth)], &wake_settled)
            .await
            .status,
        StatusCode::OK
    );
    let raw: Value =
        serde_json::from_slice(&std::fs::read(h.state.config.triage_store_path()).expect("triage")).expect("json");
    assert!(raw["marks"]["settled"].get(id(1)).is_none(), "wake must clear settlement");
    let soon = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    let seed = json!({"action": "seed", "text": "idea", "resurfaceAt": soon});
    let denied = post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &triage_auth)], &seed).await;
    assert_eq!((denied.status, denied.error().as_str()), (StatusCode::FORBIDDEN, "do this from your phone or desktop"));
    // The CSRF header is still required for devices.
    let no_csrf = post(&h.app, "/api/triage", &[("authorization", &triage_auth)], &settle_body()).await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    // GET /api/auth/device describes the token.
    let me = get(&h.app, "/api/auth/device", &[("authorization", &triage_auth)]).await;
    let me = me.json();
    assert_eq!(me["id"].as_str().map(str::len), Some(36));
    assert_json(&me, &json!({"paired": true, "id": me["id"], "scope": "triage", "label": "TV", "displays": false}));
    let unknown = get(&h.app, "/api/auth/device", &[("authorization", &format!("Device {}", "9".repeat(64)))]).await;
    assert_json(&unknown.json(), &json!({"paired": false}));
}

fn used_nip98(h: &Harness) -> usize {
    let raw: Value =
        serde_json::from_slice(&std::fs::read(h.state.config.auth_store_path()).expect("file")).expect("json");
    raw["usedNip98"].as_object().map_or(0, |m| m.len())
}

// ---- owner NIP-98 ------------------------------------------------------------------

async fn propose(h: &Harness, token: &str) -> String {
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let path = h.state.config.proposal_token_hash_path();
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(&path, format!("{hash}\n")).expect("write hash");
    let body = json!({"proposals": [{
        "rootId": id(1), "truncated": false, "verdict": "settle", "reason": "Merged.",
        "evidence": ["PR merged"], "upTo": id(1001), "upToAt": "1999-01-01T00:00:00Z"
    }]});
    let reply = post(&h.app, "/api/triage/proposals", &[("authorization", &format!("Bearer {token}"))], &body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.headers["cache-control"], "no-store");
    let recorded = reply.json()["recorded"][0].clone();
    assert_eq!(recorded["rootId"], json!(id(1)));
    assert_eq!(recorded["verdict"], json!("settle"));
    assert_eq!(recorded["truncated"], json!(false));
    assert_eq!(reply.json()["stale"], json!([]));
    recorded["id"].as_str().unwrap_or("").to_string()
}

#[tokio::test]
async fn proposals_need_the_bearer_token_and_bind_to_the_relay_version() {
    let h = h();
    let no_token = post(&h.app, "/api/triage/proposals", &[], &json!({"proposals": []})).await;
    assert_eq!(
        (no_token.status, no_token.error().as_str()),
        (StatusCode::UNAUTHORIZED, "proposal credential required")
    );
    let wrong =
        post(&h.app, "/api/triage/proposals", &[("authorization", &format!("Bearer {}", "e".repeat(64)))], &json!({}))
            .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    let token = "d".repeat(64);
    let id_ = propose(&h, &token).await;
    assert_eq!(id_.len(), 36);
    // The suggestion shows on the thread, current (not stale), and counts.
    let payload = get(&h.app, "/api/triage", &[]).await.json();
    let proposal = payload["threads"][0]["proposal"].clone();
    assert_eq!(proposal["stale"], json!(false));
    assert_eq!(proposal["upToAt"], json!("2026-10-02T00:10:00+00:00"), "the time comes from the relay");
    assert_eq!(proposal["by"], json!("fizz"));
    assert_eq!(payload["counts"]["suggestedSettles"], json!(1));
    // A suggestion for an older version is reported stale, not recorded.
    let old = json!({"proposals": [{
        "rootId": id(1), "truncated": false, "verdict": "keep", "reason": "x", "upTo": id(7), "upToAt": "2026-01-01T00:00:00Z"
    }]});
    let reply = post(&h.app, "/api/triage/proposals", &[("authorization", &format!("Bearer {token}"))], &old).await;
    assert_json(&reply.json(), &json!({"recorded": [], "stale": [id(1)]}));
    // A device token is not a proposal credential.
    let device = pair_device(&h, "triage").await;
    let as_device =
        post(&h.app, "/api/triage/proposals", &[("authorization", &format!("Device {device}"))], &old).await;
    assert_eq!(as_device.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn accepting_a_suggestion_needs_the_owner_and_is_refused_for_everyone_else() {
    let h = recent_h();
    let proposal_id = propose(&h, &"d".repeat(64)).await;
    let accept = json!({"action": "accept", "items": [{"rootId": id(1), "proposalId": proposal_id}]});
    let bytes = accept.to_string();
    // No credential at all, and the CSRF header alone: sign in.
    let anon = post(&h.app, "/api/triage", &CSRF, &accept).await;
    assert_eq!((anon.status, anon.error().as_str()), (StatusCode::UNAUTHORIZED, "sign in to do this"));
    // A triage device cannot accept.
    let device = pair_device(&h, "triage").await;
    let dev =
        post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("authorization", &format!("Device {device}"))], &accept)
            .await;
    assert_eq!((dev.status, dev.error().as_str()), (StatusCode::FORBIDDEN, "do this from your phone or desktop"));
    // The owner's per-request NIP-98 signature does, with no x-buzz-triage header.
    let auth = nostr_header(&h.owner, "/api/triage", "POST", Some(bytes.as_bytes()));
    let ok = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/triage")
            .header("authorization", auth)
            .body(Body::from(bytes.clone()))
            .expect("req"),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.error());
    let body = ok.json();
    assert!(body.get("refused").is_none());
    assert_eq!(thread_status(&body, 1), json!("settled"));
    let thread = body["threads"].as_array().and_then(|t| t.iter().find(|th| th["rootId"] == json!(id(1)))).cloned();
    assert_eq!(thread.map(|t| t["proposal"].clone()), Some(json!(null)));
}

#[tokio::test]
async fn undo_reverses_a_fresh_settle_once_and_reports_refusals() {
    let h = recent_h();
    let settled = post(&h.app, "/api/triage", &CSRF, &settle_body()).await;
    assert_eq!(thread_status(&settled.json(), 1), json!("settled"));
    let undo = json!({"action": "undo", "rootIds": [id(1)]});
    let reply = post(&h.app, "/api/triage", &CSRF, &undo).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let body = reply.json();
    assert!(body.get("refused").is_none());
    assert_ne!(thread_status(&body, 1), json!("settled"));
    // Nothing left to undo.
    let again = post(&h.app, "/api/triage", &CSRF, &undo).await.json();
    assert_eq!(again["refused"], json!([id(1)]));
}

#[tokio::test]
async fn a_suggestion_is_not_accepted_while_an_agent_waits_on_the_owner() {
    let h = harness_with(|owner| {
        let mut relay = relay_with_threads(owner);
        let now = hive_api::jstime::iso_ms(hive_api::jstime::now_ms());
        relay.facts[0]["lastAt"] = json!(now);
        relay.facts[0]["askId"] = json!(id(1001));
        relay.facts[0]["askAt"] = json!(now);
        relay.facts[0]["askTail"] = json!("Which host?\n\nStatus: question");
        relay.versions[0]["lastAt"] = json!(now);
        relay
    });
    let proposal_id = propose(&h, &"d".repeat(64)).await;
    let bytes = json!({"action": "accept", "items": [{"rootId": id(1), "proposalId": proposal_id}]}).to_string();
    let auth = nostr_header(&h.owner, "/api/triage", "POST", Some(bytes.as_bytes()));
    let reply = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/triage")
            .header("authorization", auth)
            .body(Body::from(bytes))
            .expect("req"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let body = reply.json();
    assert_eq!(body["refused"], json!([id(1)]));
    assert_ne!(thread_status(&body, 1), json!("settled"));
}

#[tokio::test]
async fn a_replayed_nip98_event_is_refused() {
    let h = h();
    let proposal_id = propose(&h, &"d".repeat(64)).await;
    let bytes = json!({"action": "accept", "items": [{"rootId": id(1), "proposalId": proposal_id}]}).to_string();
    let auth = nostr_header(&h.owner, "/api/triage", "POST", Some(bytes.as_bytes()));
    let build = |auth: &str| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/triage")
            .header("authorization", auth)
            .body(Body::from(bytes.clone()))
            .expect("req")
    };
    assert_eq!(send(&h.app, build(&auth)).await.status, StatusCode::OK);
    let replay = send(&h.app, build(&auth)).await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    assert!(replay.error().contains("already used"), "{}", replay.error());
    // The replay cache lives in the auth state file.
    let raw: Value =
        serde_json::from_slice(&std::fs::read(h.state.config.auth_store_path()).expect("file")).expect("json");
    assert_eq!(raw["usedNip98"].as_object().map(|m| m.len()), Some(1));
}

#[tokio::test]
async fn nip98_failures_at_the_router_wrong_key_stale_url_method_and_payload() {
    let h = h();
    let body = json!({"action": "settle", "items": [{"rootId": id(1), "upTo": id(1001), "upToAt": "2026-10-02T00:10:00+00:00"}]}).to_string();
    let send_with = |auth: String, uri: &'static str, payload: String| {
        let app = h.app.clone();
        async move {
            send(
                &app,
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("authorization", auth)
                    .body(Body::from(payload))
                    .expect("req"),
            )
            .await
        }
    };
    let stranger = nostr::Keys::generate();
    let wrong_key =
        send_with(nostr_header(&stranger, "/api/triage", "POST", Some(body.as_bytes())), "/api/triage", body.clone())
            .await;
    assert_eq!(wrong_key.status, StatusCode::UNAUTHORIZED);
    assert!(wrong_key.error().contains("owner key"));
    let stale = send_with(
        nostr_header_with(&h.owner, &format!("{ORIGIN}/api/triage"), "POST", Some(body.as_bytes()), now_secs() - 120),
        "/api/triage",
        body.clone(),
    )
    .await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED);
    assert!(stale.error().contains("outside"));
    let wrong_url = send_with(
        nostr_header(&h.owner, "/api/triage?x=1", "POST", Some(body.as_bytes())),
        "/api/triage",
        body.clone(),
    )
    .await;
    assert!(wrong_url.error().contains("u tag"), "{}", wrong_url.error());
    let wrong_method =
        send_with(nostr_header(&h.owner, "/api/triage", "PUT", Some(body.as_bytes())), "/api/triage", body.clone())
            .await;
    assert!(wrong_method.error().contains("method"));
    let no_payload = send_with(nostr_header(&h.owner, "/api/triage", "POST", None), "/api/triage", body.clone()).await;
    assert!(no_payload.error().contains("payload tag is required"));
    let bad_payload =
        send_with(nostr_header(&h.owner, "/api/triage", "POST", Some(b"{}")), "/api/triage", body.clone()).await;
    assert!(bad_payload.error().contains("does not match"));
    // None of the failures changed anything.
    assert!(!h.state.config.triage_store_path().exists());
    // And the right one works (settle is an ordinary action).
    let ok = send_with(nostr_header(&h.owner, "/api/triage", "POST", Some(body.as_bytes())), "/api/triage", body).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.error());
}

#[tokio::test]
async fn a_device_or_bearer_token_alongside_a_nip98_header_is_refused_for_owner_actions() {
    let h = h();
    let device = pair_device(&h, "triage").await;
    let proposal_id = propose(&h, &"d".repeat(64)).await;
    let accept = json!({"action": "accept", "items": [{"rootId": id(1), "proposalId": proposal_id}]}).to_string();
    let used_before = used_nip98(&h);
    let nostr = nostr_header(&h.owner, "/api/triage", "POST", Some(accept.as_bytes()));
    let device_auth = format!("Device {device}");
    let bearer_auth = format!("Bearer {}", "d".repeat(64));
    for (name, extra, status, message) in [
        ("device", device_auth.as_str(), StatusCode::FORBIDDEN, "do this from your phone or desktop"),
        ("bearer", bearer_auth.as_str(), StatusCode::FORBIDDEN, "proposal credentials cannot change triage state"),
    ] {
        let reply = send(
            &h.app,
            Request::builder()
                .method(Method::POST)
                .uri("/api/triage")
                .header("authorization", &nostr)
                .header("authorization", extra)
                .body(Body::from(accept.clone()))
                .expect("req"),
        )
        .await;
        assert_eq!((reply.status, reply.error().as_str()), (status, message), "{name}");
    }
    // The refused attempts did not burn the NIP-98 event: nothing was consumed or settled.
    assert_eq!(used_nip98(&h), used_before);
    assert!(
        !h.state.config.triage_store_path().exists() || {
            let store: Value =
                serde_json::from_slice(&std::fs::read(h.state.config.triage_store_path()).expect("file"))
                    .expect("json");
            store["settled"].as_object().is_some_and(|m| m.is_empty())
        }
    );
    // The same device token on GET /api/auth/devices is not owner either.
    let list = get(&h.app, "/api/auth/devices", &[("authorization", &device_auth)]).await;
    assert_eq!(list.status, StatusCode::FORBIDDEN);
    // ... even when a valid owner session cookie rides along with it.
    let cookie = sign_in(&h).await;
    let mixed = get(&h.app, "/api/auth/devices", &[("authorization", &device_auth), ("cookie", &cookie)]).await;
    assert_eq!(mixed.status, StatusCode::FORBIDDEN);
    assert_eq!(get(&h.app, "/api/auth/devices", &[("cookie", &cookie)]).await.status, StatusCode::OK);
}

/// Sign in through the real endpoint; returns the `buzz_triage=<token>` cookie pair.
async fn sign_in(h: &Harness) -> String {
    let header = nostr_header(&h.owner, "/api/auth/session", "POST", None);
    let decoded =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, header.trim_start_matches("Nostr "));
    let event: Value = serde_json::from_slice(&decoded.expect("b64")).expect("json");
    let reply = post(&h.app, "/api/auth/session", &CSRF, &json!({"event": event})).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    reply.headers["set-cookie"].to_str().unwrap_or("").split(';').next().unwrap_or("").to_string()
}

// ---- device pairing and owner management ------------------------------------------------

#[tokio::test]
async fn device_pairing_start_poll_golden() {
    let h = h();
    let missing = post(&h.app, "/api/auth/device", &[], &json!({"action": "start"})).await;
    assert_eq!((missing.status, missing.error().as_str()), (StatusCode::FORBIDDEN, "x-buzz-triage header required"));
    let start = post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "start", "label": "Lounge TV"})).await;
    assert_eq!(start.status, StatusCode::OK);
    assert_eq!(start.headers["cache-control"], "no-store");
    let body = start.json();
    let mut keys: Vec<&str> = body.as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
    keys.sort_unstable();
    assert_eq!(keys, vec!["deviceCode", "expiresAt", "userCode"]);
    assert_eq!(body["userCode"].as_str().map(str::len), Some(8));
    assert_eq!(body["deviceCode"].as_str().map(str::len), Some(64));
    let poll =
        post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "poll", "deviceCode": body["deviceCode"]})).await;
    assert_json(&poll.json(), &json!({"status": "pending", "expiresAt": body["expiresAt"]}));
    let bad = post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "poll", "deviceCode": "short"})).await;
    assert_eq!((bad.status, bad.error().as_str()), (StatusCode::BAD_REQUEST, "deviceCode must be 64 hex"));
    let unknown = post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "dance"})).await;
    assert_eq!((unknown.status, unknown.error().as_str()), (StatusCode::BAD_REQUEST, "unknown action"));
    let gone = post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "poll", "deviceCode": "0".repeat(64)})).await;
    assert_json(&gone.json(), &json!({"status": "expired"}));
}

#[tokio::test]
async fn the_owner_lists_describes_approves_and_revokes_devices_with_nip98() {
    let h = h();
    // Not signed in: 401.
    let anon = get(&h.app, "/api/auth/devices", &[]).await;
    assert_eq!((anon.status, anon.error().as_str()), (StatusCode::UNAUTHORIZED, "sign in to do this"));
    let start = post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "start", "label": "Bedroom"})).await;
    let user_code = start.json()["userCode"].as_str().unwrap_or("").to_string();
    // ?pair=<code> describes the pending pairing.
    let uri = format!("/api/auth/devices?pair={}-{}", user_code[..4].to_lowercase(), &user_code[4..]);
    let pending = get(&h.app, &uri, &[("authorization", &nostr_header(&h.owner, &uri, "GET", None))]).await;
    assert_eq!(pending.status, StatusCode::OK, "{}", pending.error());
    assert_json(&pending.json(), &json!({"pending": {"label": "Bedroom", "expiresAt": start.json()["expiresAt"]}}));
    let none = "/api/auth/devices?pair=ZZZZZZZZ";
    let missing = get(&h.app, none, &[("authorization", &nostr_header(&h.owner, none, "GET", None))]).await;
    assert_eq!(
        (missing.status, missing.error().as_str()),
        (StatusCode::NOT_FOUND, "no pending pairing with that code (it may have expired)")
    );
    let badcode = "/api/auth/devices?pair=abc";
    let bad = get(&h.app, badcode, &[("authorization", &nostr_header(&h.owner, badcode, "GET", None))]).await;
    assert_eq!((bad.status, bad.error().as_str()), (StatusCode::BAD_REQUEST, "pairing code must be 8 characters"));
    // Approve (same body and response as buzz-ui).
    let approve = json!({"action": "approve", "userCode": user_code, "scope": "triage"}).to_string();
    let auth = nostr_header(&h.owner, "/api/auth/devices", "POST", Some(approve.as_bytes()));
    let approved = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/auth/devices")
            .header("authorization", auth)
            .body(Body::from(approve))
            .expect("req"),
    )
    .await;
    assert_json(&approved.json(), &json!({"approved": true, "label": "Bedroom"}));
    let poll =
        post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "poll", "deviceCode": start.json()["deviceCode"]}))
            .await;
    assert_eq!(poll.json()["status"], json!("approved"));
    assert_eq!(poll.json()["scope"], json!("triage"));
    // List.
    let list = get(
        &h.app,
        "/api/auth/devices",
        &[("authorization", &nostr_header(&h.owner, "/api/auth/devices", "GET", None))],
    )
    .await;
    let devices = list.json()["devices"].clone();
    assert_eq!(devices.as_array().map(Vec::len), Some(1));
    assert_eq!(devices[0]["label"], json!("Bedroom"));
    assert_eq!(devices[0]["scope"], json!("triage"));
    let device_id = devices[0]["id"].as_str().unwrap_or("").to_string();
    assert!(devices[0]["createdAt"].is_string());
    // Revoke.
    let revoke = json!({"action": "revoke", "id": device_id}).to_string();
    let auth = nostr_header(&h.owner, "/api/auth/devices", "POST", Some(revoke.as_bytes()));
    let revoked = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/auth/devices")
            .header("authorization", auth)
            .body(Body::from(revoke))
            .expect("req"),
    )
    .await;
    assert_json(&revoked.json(), &json!({"revoked": true}));
    let token = poll.json()["token"].as_str().unwrap_or("").to_string();
    let after = get(&h.app, "/api/auth/device", &[("authorization", &format!("Device {token}"))]).await;
    assert_json(&after.json(), &json!({"paired": false}));
    // Validation errors keep buzz-ui's bodies.
    for (body, message) in [
        (json!({"action": "approve", "userCode": "ABCD2345", "scope": "admin"}), "scope must be view or triage"),
        (json!({"action": "revoke", "id": "nope"}), "id must be a device id"),
        (json!({"action": "explode"}), "unknown action"),
    ] {
        let raw = body.to_string();
        let auth = nostr_header(&h.owner, "/api/auth/devices", "POST", Some(raw.as_bytes()));
        let reply = send(
            &h.app,
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/devices")
                .header("authorization", auth)
                .body(Body::from(raw))
                .expect("req"),
        )
        .await;
        assert_eq!((reply.status, reply.error().as_str()), (StatusCode::BAD_REQUEST, message));
    }
}

#[tokio::test]
async fn session_sign_in_cookie_put_and_delete() {
    let h = h();
    let initial = get(&h.app, "/api/auth/session", &[]).await;
    assert_json(&initial.json(), &json!({"signedIn": false, "requireSession": false}));
    // Sign-in needs the CSRF header; a bad event is 401.
    let event = {
        let h2 = nostr_header(&h.owner, "/api/auth/session", "POST", None);
        let decoded =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, h2.trim_start_matches("Nostr "))
                .expect("b64");
        serde_json::from_slice::<Value>(&decoded).expect("json")
    };
    assert_eq!(post(&h.app, "/api/auth/session", &[], &json!({"event": event})).await.status, StatusCode::FORBIDDEN);
    let bad = post(&h.app, "/api/auth/session", &CSRF, &json!({"event": {}})).await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    let signed_in = post(
        &h.app,
        "/api/auth/session",
        &[("x-buzz-triage", "1"), ("user-agent", "TestAgent/1")],
        &json!({"event": event}),
    )
    .await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.error());
    let body = signed_in.json();
    assert_eq!(body["signedIn"], json!(true));
    assert!(body["expiresAt"].as_str().is_some_and(|s| s.ends_with('Z')));
    let cookie = signed_in.headers["set-cookie"].to_str().unwrap_or("").to_string();
    assert!(cookie.starts_with("buzz_triage="), "{cookie}");
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("Secure")
            && cookie.contains("SameSite=Strict")
            && cookie.contains("Path=/")
    );
    // Replaying the same sign-in event fails.
    let replay = post(&h.app, "/api/auth/session", &CSRF, &json!({"event": event})).await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    let token = cookie.split(';').next().unwrap_or("").to_string();
    let signed = get(&h.app, "/api/auth/session", &[("cookie", &token)]).await;
    assert_json(&signed.json(), &json!({"signedIn": true, "requireSession": false}));
    // The cookie is the owner for accept (with the CSRF header) and for GET /devices.
    let list = get(&h.app, "/api/auth/devices", &[("cookie", &token)]).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_json(&list.json(), &json!({"devices": [], "posters": []}));
    // PUT requireSession via the cookie.
    let put = |headers: &[(&str, &str)], body: Value| {
        let app = h.app.clone();
        let req = request(Method::PUT, "/api/auth/session", headers, Some(&body));
        async move { send(&app, req).await }
    };
    let no_csrf = put(&[("cookie", &token)], json!({"requireSession": true})).await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    let anon = put(&CSRF, json!({"requireSession": true})).await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
    let ok = put(&[("x-buzz-triage", "1"), ("cookie", &token)], json!({"requireSession": true})).await;
    assert_json(&ok.json(), &json!({"signedIn": true, "requireSession": true}));
    let wrong_type = put(&[("x-buzz-triage", "1"), ("cookie", &token)], json!({"requireSession": "yes"})).await;
    assert_eq!(
        (wrong_type.status, wrong_type.error().as_str()),
        (StatusCode::BAD_REQUEST, "requireSession must be true or false")
    );
    // Require-session now gates ordinary writes.
    let gated = post(&h.app, "/api/triage", &CSRF, &settle_body()).await;
    assert_eq!((gated.status, gated.error().as_str()), (StatusCode::UNAUTHORIZED, "sign in to do this"));
    let allowed = post(&h.app, "/api/triage", &[("x-buzz-triage", "1"), ("cookie", &token)], &settle_body()).await;
    assert_eq!(allowed.status, StatusCode::OK);
    // ... but a valid NIP-98 signature is the owner too.
    let body = json!({"action": "unsettle", "rootIds": [id(1)]}).to_string();
    let auth = nostr_header(&h.owner, "/api/triage", "POST", Some(body.as_bytes()));
    let by_nostr = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/triage")
            .header("authorization", auth)
            .body(Body::from(body))
            .expect("req"),
    )
    .await;
    assert_eq!(by_nostr.status, StatusCode::OK, "{}", by_nostr.error());
    // PUT with NIP-98 and a payload tag, no x-buzz-triage and no cookie.
    let raw = json!({"requireSession": false}).to_string();
    let auth = nostr_header(&h.owner, "/api/auth/session", "PUT", Some(raw.as_bytes()));
    let via = send(
        &h.app,
        Request::builder()
            .method(Method::PUT)
            .uri("/api/auth/session")
            .header("authorization", auth)
            .body(Body::from(raw))
            .expect("req"),
    )
    .await;
    assert_json(&via.json(), &json!({"signedIn": true, "requireSession": false}));
    // Sign out.
    let out =
        send(&h.app, request(Method::DELETE, "/api/auth/session", &[("x-buzz-triage", "1"), ("cookie", &token)], None))
            .await;
    assert_json(&out.json(), &json!({"signedIn": false}));
    assert!(out.headers["set-cookie"].to_str().unwrap_or("").contains("Max-Age=0"));
    let after = get(&h.app, "/api/auth/session", &[("cookie", &token)]).await;
    assert_eq!(after.json()["signedIn"], json!(false));
    assert_eq!(
        send(&h.app, request(Method::DELETE, "/api/auth/session", &[], None)).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_session_in_a_later_cookie_header_can_write() {
    let h = harness_requiring_auth_with(relay_with_threads);
    let cookie = sign_in(&h).await;
    let headers = [CSRF[0], ("cookie", "theme=dark"), ("cookie", cookie.as_str())];
    let saved = post(&h.app, "/api/triage", &headers, &settle_body()).await;
    assert_eq!(saved.status, StatusCode::OK);
    assert_eq!(saved.json()["revision"], 1);
}

#[tokio::test]
async fn ambiguous_session_cookies_cannot_change_saved_triage() {
    let h = harness_requiring_auth_with(relay_with_threads);
    let cookie = sign_in(&h).await;
    let headers = [CSRF[0], ("cookie", cookie.as_str())];
    assert_eq!(post(&h.app, "/api/triage", &headers, &settle_body()).await.status, StatusCode::OK);
    let path = h.state.config.triage_store_path();
    let saved = std::fs::read(&path).expect("settled triage");
    let undo = json!({"action": "unsettle", "rootIds": [id(1)]});
    let combined = format!("{cookie}; {cookie}");
    for ambiguous in [
        vec![CSRF[0], headers[1], headers[1]],
        vec![CSRF[0], ("cookie", combined.as_str())],
        vec![CSRF[0], ("cookie", "buzz_triage="), headers[1]],
    ] {
        let reply = post(&h.app, "/api/triage", &ambiguous, &undo).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(std::fs::read(&path).expect("triage after refusal"), saved);
    }
    assert_eq!(post(&h.app, "/api/triage", &headers, &undo).await.status, StatusCode::OK);
    assert_ne!(std::fs::read(path).expect("updated triage"), saved);
}

#[tokio::test]
async fn cross_site_sign_out_leaves_the_owner_signed_in() {
    let h = harness_requiring_auth();
    let cookie = sign_in(&h).await;
    let headers = [CSRF[0], ("cookie", cookie.as_str()), ("host", "hive.test"), ("origin", "https://other.test")];
    let reply = send(&h.app, request(Method::DELETE, "/api/auth/session", &headers, None)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(!reply.headers.contains_key("set-cookie"));
    assert_eq!(get(&h.app, "/api/auth/devices", &[("cookie", &cookie)]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn signed_out_cookie_loses_read_and_write_access_even_if_the_browser_keeps_it() {
    let h = harness_requiring_auth_with(relay_with_threads);
    let cookie = sign_in(&h).await;
    let headers = [CSRF[0], ("cookie", cookie.as_str())];
    let out = send(&h.app, request(Method::DELETE, "/api/auth/session", &headers, None)).await;
    assert_eq!(out.status, StatusCode::OK);
    assert_eq!(get(&h.app, "/api/triage", &headers).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&h.app, "/api/triage", &headers, &settle_body()).await.status, StatusCode::UNAUTHORIZED);
    assert!(!h.state.config.triage_store_path().exists());
}

#[tokio::test]
async fn usage_without_a_feed_preserves_the_response_shape() {
    let h = h();
    let reply = get(&h.app, "/api/usage?fresh=1", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["cacheSeconds"], json!(300));
    assert!(body["refreshedAt"].is_string());
    assert_eq!(body["providers"], json!([]));
}

async fn owner_post(h: &Harness, body: &Value) -> Reply {
    let raw = body.to_string();
    let auth = nostr_header(&h.owner, "/api/auth/devices", "POST", Some(raw.as_bytes()));
    send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/auth/devices")
            .header("authorization", auth)
            .body(Body::from(raw))
            .expect("request"),
    )
    .await
}

#[tokio::test]
async fn owner_approves_and_revokes_a_tv_posting_key() {
    let h = h();
    let tv = "ab".repeat(32);
    // Only the owner may approve: a paired device cannot.
    let device = pair_device(&h, "triage").await;
    let by_device = post(
        &h.app,
        "/api/auth/devices",
        &[("x-buzz-triage", "1"), ("authorization", &format!("Device {device}"))],
        &json!({"action": "approve-poster", "pubkey": tv}),
    )
    .await;
    assert_eq!(by_device.status, StatusCode::FORBIDDEN);
    // Bad keys and the owner's own key are refused.
    for bad in ["xyz".to_string(), h.owner.public_key().to_hex()] {
        let reply = owner_post(&h, &json!({"action": "approve-poster", "pubkey": bad})).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.error());
    }
    let approved = owner_post(&h, &json!({"action": "approve-poster", "pubkey": tv, "label": "Owner (TV)"})).await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.error());
    assert_eq!(approved.json()["approved"], true);
    let config = get(&h.app, "/api/chat/config", &[]).await;
    assert_eq!(config.json()["ownerAliases"], json!([tv]));
    let list_uri = "/api/auth/devices";
    let list = get(&h.app, list_uri, &[("authorization", &nostr_header(&h.owner, list_uri, "GET", None))]).await;
    assert_eq!(list.json()["posters"][0]["pubkey"], tv);
    assert_eq!(list.json()["posters"][0]["label"], "Owner (TV)");
    // The alias is never an owner credential.
    let tv_keys = nostr::Keys::generate();
    let as_tv = get(&h.app, list_uri, &[("authorization", &nostr_header(&tv_keys, list_uri, "GET", None))]).await;
    assert_eq!(as_tv.status, StatusCode::UNAUTHORIZED);
    let revoked = owner_post(&h, &json!({"action": "revoke-poster", "pubkey": tv})).await;
    assert_eq!(revoked.json()["revoked"], true);
    // A different body (upper case) so the NIP-98 event is not a same-second replay.
    let again = owner_post(&h, &json!({"action": "revoke-poster", "pubkey": tv.to_uppercase()})).await;
    assert_eq!(again.json()["revoked"], false);
    assert_eq!(get(&h.app, "/api/chat/config", &[]).await.json()["ownerAliases"], json!([]));
}

#[tokio::test]
async fn the_unauthenticated_pairing_endpoint_cannot_approve_posting_keys() {
    let h = h();
    let reply = post(
        &h.app,
        "/api/auth/device",
        &[("x-buzz-triage", "1")],
        &json!({"action": "approve-poster", "pubkey": "ab".repeat(32)}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&h.app, "/api/chat/config", &[]).await.json()["ownerAliases"], json!([]));
}

// ---- self-hosted servers: sign-in required for reads too ---------------------------------

#[tokio::test]
async fn require_auth_refuses_anonymous_reads_and_writes() {
    let h = harness_requiring_auth();
    for uri in [
        "/api/triage",
        &format!("/api/triage/thread?root={}", id(1)),
        "/api/search?q=hello",
        "/api/agents",
        "/api/changes",
    ] {
        let reply = get(&h.app, uri, &[]).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}: {}", reply.error());
    }
    // Reproduction: an anonymous snooze with only the CSRF header.
    let snooze = json!({"action": "snooze", "rootIds": [id(1)]});
    let reply = post(&h.app, "/api/triage", &CSRF, &snooze).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.error());
    // The version handshake and the sign-in / pairing flows stay open.
    assert_eq!(get(&h.app, "/api/version", &[]).await.status, StatusCode::OK);
    let start = post(&h.app, "/api/auth/device", &CSRF, &json!({"action": "start", "label": "Phone"})).await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.error());
    // A stranger's signature is not the owner's.
    let stranger = nostr::Keys::generate();
    let reply =
        get(&h.app, "/api/triage", &[("authorization", &nostr_header(&stranger, "/api/triage", "GET", None))]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    // A made-up device token is refused.
    let reply = get(&h.app, "/api/triage", &[("authorization", &format!("Device {}", "9".repeat(64)))]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn require_auth_lets_the_owner_and_paired_devices_read() {
    let h = harness_requiring_auth();
    let signed = nostr_header(&h.owner, "/api/triage", "GET", None);
    assert_eq!(get(&h.app, "/api/triage", &[("authorization", &signed)]).await.status, StatusCode::OK);
    let cookie = sign_in(&h).await;
    assert_eq!(get(&h.app, "/api/triage", &[("cookie", &cookie)]).await.status, StatusCode::OK);
    let device = pair_device(&h, "view").await;
    let reply = get(&h.app, "/api/triage", &[("authorization", &format!("Device {device}"))]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
}

#[tokio::test]
async fn setup_status_is_the_open_handshake_after_a_claim() {
    let h = harness_requiring_auth();
    // A claimed server: owner.json and the installation key exist.
    let base = h.state.config.state_base.clone();
    let install = nostr::Keys::generate();
    std::fs::create_dir_all(base.join("setup")).unwrap();
    std::fs::write(
        base.join("setup/install-key.json"),
        json!({"secretKey": install.secret_key().to_secret_hex(), "pubkey": install.public_key().to_hex(), "createdAt": "x"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        base.join("owner.json"),
        json!({"pubkey": h.owner.public_key().to_hex(), "claimedAt": "x"}).to_string(),
    )
    .unwrap();
    let reply = get(&h.app, "/api/setup/status", &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let body = reply.json();
    assert_eq!(body["claimed"], json!(true));
    assert_eq!(body["owner"], json!(h.owner.public_key().to_hex()));
    assert_eq!(body["ownerSource"], json!("claim"));
    assert_eq!(body["installPubkey"], json!(install.public_key().to_hex()));
    assert_eq!(body["authRequired"], json!(true));
    assert_eq!(body["mode"], json!("normal"));
    assert_eq!(body["version"]["version"], json!(env!("CARGO_PKG_VERSION")));
    let bootstrap = body["capabilities"]["bootstrap"].as_array().unwrap();
    assert!(bootstrap.contains(&json!("owner-nip98-v1")) && bootstrap.contains(&json!("device-pairing-v1")));
    // No agent host in the harness.
    assert_eq!(body["capabilities"]["hosted"], json!({"available": false}));
    assert!(!body.to_string().contains(&install.secret_key().to_secret_hex()), "no key material");
}

#[tokio::test]
async fn setup_status_on_a_configured_owner_says_so() {
    let h = h();
    let body = get(&h.app, "/api/setup/status", &[]).await.json();
    assert_eq!(body["claimed"], json!(true));
    assert_eq!(body["ownerSource"], json!("config"));
    assert_eq!(body["installPubkey"], json!(null));
    assert_eq!(body["authRequired"], json!(false));
}

#[tokio::test]
async fn without_require_auth_reads_stay_open_for_the_private_deployment() {
    assert_eq!(get(&h().app, "/api/triage", &[]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn thread_endpoint_parses_progress_cards_choices_approvals_and_routines() {
    let agent_hex = "aa".repeat(32);
    let ask_id = id(5001);
    let choice_id = id(5002);
    let routine_req_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let expected_uuid = "01234567-89ab-8def-8123-456789abcdef";
    let h = harness_with(|owner_hex| FakeRelay {
        profiles: vec![(agent_hex.clone(), r#"{"display_name":"Fizz"}"#.to_string())],
        events: vec![
            json!({
                "id": ask_id,
                "pubkey": owner_hex,
                "createdAt": "2026-10-02T00:00:00+00:00",
                "content": "@Fizz set up the nightly check",
                "mentionsOwner": false,
                "clipped": false,
                "total": 4
            }),
            json!({
                "id": choice_id,
                "pubkey": agent_hex,
                "replyTo": ask_id,
                "createdAt": "2026-10-02T00:05:00+00:00",
                "content": "Which region?\nChoices: Sydney / Tokyo\nStatus: question",
                "mentionsOwner": true,
                "clipped": false,
                "total": 4
            }),
            json!({
                "id": id(5003),
                "pubkey": owner_hex,
                "replyTo": choice_id,
                "createdAt": "2026-10-02T00:06:00+00:00",
                "content": "@Fizz Sydney",
                "mentionsOwner": false,
                "clipped": false,
                "total": 4
            }),
            json!({
                "id": routine_req_id,
                "pubkey": agent_hex,
                "replyTo": id(5003),
                "createdAt": "2026-10-02T00:07:00+00:00",
                "content": format!(
                    "Ready.\nRoutine: Nightly check\nEvery: hive-routine v1 repeat=daily tz=Australia/Melbourne at=07:00 agent={agent_hex}\nTask: check Sydney status\nApprove: create routine \"Nightly check\"\nStatus: review"
                ),
                "mentionsOwner": true,
                "clipped": false,
                "total": 4
            }),
        ],
        ..Default::default()
    });
    let reply = get(&h.app, &format!("/api/triage/thread?root={ask_id}"), &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["events"][1]["choices"]["answered"], json!(true));
    assert_eq!(
        body["events"][1]["choices"]["questions"],
        json!([{"prompt": "Which region?", "options": ["Sydney", "Tokyo"], "multiple": false}])
    );
    assert_eq!(body["items"].as_array().unwrap().len(), 4);
    assert_eq!(body["items"][1]["kind"], json!("card"));
    assert_eq!(body["items"][1]["card"]["state"], json!("question"));
    assert_eq!(body["items"][3]["kind"], json!("card"));
    assert_eq!(body["items"][3]["card"]["state"], json!("review"));
    assert_eq!(body["items"][3]["card"]["approval"]["action"], json!("create routine \"Nightly check\""));
    assert_eq!(body["items"][3]["card"]["approval"]["superseded"], json!(false));
    assert_eq!(body["items"][3]["card"]["approval"]["routine"]["routineId"], json!(expected_uuid));
    assert_eq!(body["items"][3]["card"]["approval"]["routine"]["problem"], json!(null));
    assert_eq!(body["items"][3]["card"]["approval"]["routine"]["created"], json!(false));
}

#[tokio::test]
async fn require_auth_allows_proposal_bearer_only_on_proposals() {
    let h = harness_requiring_auth_with(|_| FakeRelay {
        versions: vec![json!({
            "root": id(1),
            "lastId": id(2),
            "lastAt": "2026-10-01T00:01:00+00:00",
            "n": 2,
            "clipped": false,
        })],
        ..Default::default()
    });
    let token = "d".repeat(64);
    let hash_file = h.state.config.proposal_token_hash_path();
    std::fs::create_dir_all(hash_file.parent().unwrap()).unwrap();
    std::fs::write(&hash_file, hive_api::auth::store::sha256_hex(&token)).unwrap();
    let body = json!({"proposals": [{
        "rootId": id(1),
        "truncated": false,
        "verdict": "settle",
        "reason": "answered",
        "evidence": ["done"],
        "upTo": id(2),
        "upToAt": "2026-10-01T00:01:00+00:00",
    }]});
    let auth = format!("Bearer {token}");
    let reply = post(&h.app, "/api/triage/proposals", &[("authorization", &auth)], &body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json()["recorded"].as_array().unwrap().len(), 1);
    // Anonymous calls to proposals still fail inside the route.
    let anon = post(&h.app, "/api/triage/proposals", &[], &body).await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
    // The proposal bearer still cannot read search or triage.
    assert_eq!(get(&h.app, "/api/search?q=hello", &[("authorization", &auth)]).await.status, StatusCode::FORBIDDEN);
    assert_eq!(get(&h.app, "/api/triage", &[("authorization", &auth)]).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn require_auth_refuses_mixed_or_duplicate_authorization_headers() {
    let h = harness_requiring_auth();
    let signed = nostr_header(&h.owner, "/api/search?q=hello", "GET", None);
    let device = pair_device(&h, "view").await;
    let bearer = format!("Bearer {}", "a".repeat(64));
    let device_hdr = format!("Device {device}");
    for hdrs in [
        vec![("authorization", signed.as_str()), ("authorization", bearer.as_str())],
        vec![("authorization", signed.as_str()), ("authorization", device_hdr.as_str())],
        vec![("authorization", signed.as_str()), ("authorization", signed.as_str())],
        vec![("authorization", device_hdr.as_str()), ("authorization", "Other x")],
    ] {
        let reply = get(&h.app, "/api/search?q=hello", &hdrs).await;
        assert!(
            matches!(reply.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "mixed headers should fail, got {}: {}",
            reply.status,
            reply.error()
        );
    }
}

#[tokio::test]
async fn push_cookie_writes_require_csrf_while_device_tokens_work() {
    let h = harness_requiring_auth();
    let cookie = sign_in(&h).await;
    let body = json!({ "token": "ab".repeat(32), "environment": "production", "deviceName": "browser" });
    let without_csrf = post(&h.app, "/api/push/register", &[("cookie", &cookie)], &body).await;
    assert_eq!(without_csrf.status, StatusCode::FORBIDDEN);
    let with_csrf = post(&h.app, "/api/push/register", &[("cookie", &cookie), ("x-buzz-triage", "1")], &body).await;
    assert_eq!(with_csrf.status, StatusCode::OK, "{}", with_csrf.error());
    let device = pair_device(&h, "view").await;
    let dev_hdr = format!("Device {device}");
    let with_device = post(&h.app, "/api/push/register", &[("authorization", &dev_hdr)], &body).await;
    assert_eq!(with_device.status, StatusCode::OK, "{}", with_device.error());
}
