//! Owner tools: canvas and reaction reads, people and DM lookups, agent restart.
mod common;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use serde_json::json;

const ENABLED: &str = "LoadState=loaded\nUnitFileState=enabled\nActiveState=active\nSubState=running\nMainPID=42\n";
const DISABLED: &str = "LoadState=loaded\nUnitFileState=disabled\nActiveState=inactive\nSubState=dead\nMainPID=0\n";
const FAILED: &str = "LoadState=loaded\nUnitFileState=enabled\nActiveState=failed\nSubState=failed\nMainPID=0\n";

fn write_agent(h: &Harness, name: &str, pubkey: &str, extra: &str) {
    let dir = &h.state.config.agents_dir;
    std::fs::create_dir_all(dir).expect("agents dir");
    std::fs::write(
        dir.join(format!("buzz-acp-{name}.env")),
        format!("BUZZ_ACP_PUBKEY={pubkey}\nBUZZ_ACP_AGENT_COMMAND=/h/claude-agent-acp\n{extra}"),
    )
    .expect("env");
}

async fn signed(h: &Harness, method: Method, path: &str, body: Option<&str>) -> Reply {
    // Same path and body twice in one second would sign the same event id,
    // which the replay guard refuses; step the timestamp back instead.
    static STEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let back = STEP.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 30;
    let url = format!("{ORIGIN}{path}");
    let auth = nostr_header_with(&h.owner, &url, method.as_str(), body.map(str::as_bytes), now_secs() - back);
    let mut builder = Request::builder().method(method).uri(path).header("authorization", auth);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let request = builder.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string()))).expect("request");
    send(&h.app, request).await
}

async fn device_get(h: &Harness, token: &str, path: &str) -> Reply {
    let auth = format!("Device {token}");
    get(&h.app, path, &[("authorization", &auth)]).await
}

#[tokio::test]
async fn canvas_needs_a_credential_and_hides_unreadable_channels() {
    let readable = json!({"readable": true, "content": "# Plan", "updatedAt": "2026-10-27T03:13:00+00:00"});
    let h = harness(FakeRelay { canvas: Some(readable), ..FakeRelay::default() });
    let path = format!("/api/channels/{CH_DEV}/canvas");
    assert_eq!(get(&h.app, &path, &[]).await.status, StatusCode::UNAUTHORIZED);
    let tv = pair_device(&h, "view").await;
    let reply = device_get(&h, &tv, &path).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(reply.json(), json!({"content": "# Plan", "updatedAt": "2026-10-27T03:13:00+00:00"}));
    assert_eq!(reply.headers["cache-control"], "no-store");
    let bad = device_get(&h, &tv, "/api/channels/not-a-uuid/canvas").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    let none = json!({"readable": true, "content": null, "updatedAt": null});
    let h = harness(FakeRelay { canvas: Some(none), ..FakeRelay::default() });
    let reply = signed(&h, Method::GET, &path, None).await;
    assert_eq!(reply.json(), json!({"content": null, "updatedAt": null}));

    for canvas in [Some(json!({"readable": false, "content": "secret", "updatedAt": null})), None] {
        let h = harness(FakeRelay { canvas, ..FakeRelay::default() });
        let reply = signed(&h, Method::GET, &path, None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8_lossy(&reply.bytes).contains("secret"));
    }
}

#[tokio::test]
async fn reactions_validate_rows_and_report_truncation() {
    let row = |n: u64, emoji: &str| json!({"eventId": id(n), "pubkey": "AA".repeat(32), "emoji": emoji, "reactionEventId": id(n + 500)});
    let mut reactions = vec![
        row(1, "👍"),
        json!({"eventId": id(2), "pubkey": "aa".repeat(32), "emoji": "+", "reactionEventId": null}),
        json!({"eventId": "short", "pubkey": "aa".repeat(32), "emoji": "x"}),
        json!({"eventId": id(3), "pubkey": "aa".repeat(32), "emoji": ""}),
    ];
    let h = harness(FakeRelay { reactions: reactions.clone(), ..FakeRelay::default() });
    let path = format!("/api/reactions?root={}", id(1));
    assert_eq!(get(&h.app, &path, &[]).await.status, StatusCode::UNAUTHORIZED);
    let reply = signed(&h, Method::GET, &path, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(
        reply.json(),
        json!({"items": [
            {"eventId": id(1), "pubkey": "aa".repeat(32), "emoji": "👍", "reactionEventId": id(501)},
            {"eventId": id(2), "pubkey": "aa".repeat(32), "emoji": "+", "reactionEventId": null}
        ], "truncated": false})
    );
    let bad = signed(&h, Method::GET, "/api/reactions?root=xyz", None).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    reactions = (0..1001).map(|n| row(n + 10, "👍")).collect();
    let h = harness(FakeRelay { reactions, ..FakeRelay::default() });
    let reply = signed(&h, Method::GET, &path, None).await;
    assert_eq!(reply.json()["items"].as_array().map(Vec::len), Some(1000));
    assert_eq!(reply.json()["truncated"], true);
}

#[tokio::test]
async fn people_skip_the_owner_and_archived_agents_and_flag_agents() {
    let live = "a1".repeat(32);
    let archived = "a2".repeat(32);
    let human = "b1".repeat(32);
    let h = harness_with(|owner| FakeRelay {
        relay_members: vec![
            json!({"pubkey": owner, "role": "owner"}),
            json!({"pubkey": live, "role": "member"}),
            json!({"pubkey": archived, "role": "member"}),
            json!({"pubkey": human.to_uppercase(), "role": "admin"}),
            json!({"pubkey": "nope", "role": "member"}),
        ],
        profiles: vec![(human.clone(), r#"{"display_name":"Will"}"#.into())],
        ..FakeRelay::default()
    });
    // Agent pubkeys are cached by name for the process: names unique to this test.
    write_agent(&h, "pal", &live, "BUZZ_ACP_DISPLAY_NAME=AgentB\n");
    write_agent(&h, "gone", &archived, "BUZZ_UI_ARCHIVED=true\n");
    assert_eq!(get(&h.app, "/api/people", &[]).await.status, StatusCode::UNAUTHORIZED);
    // The member directory is the owner's: no paired device, whatever its scope.
    for scope in ["view", "triage"] {
        let token = pair_device(&h, scope).await;
        assert_eq!(device_get(&h, &token, "/api/people").await.status, StatusCode::FORBIDDEN, "{scope}");
        assert_eq!(
            device_get(&h, &token, &format!("/api/dms?participants={live}")).await.status,
            StatusCode::FORBIDDEN,
            "{scope}"
        );
    }
    let reply = signed(&h, Method::GET, "/api/people", None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    assert_eq!(
        reply.json(),
        json!({"members": [
            {"pubkey": live, "role": "member", "label": "AgentB", "isAgent": true},
            {"pubkey": human, "role": "admin", "label": "Will", "isAgent": false}
        ]})
    );
}

#[tokio::test]
async fn dm_lookup_uses_the_relay_participant_hash_and_reports_hidden() {
    let a = "a1".repeat(32);
    let b = "b1".repeat(32);
    let (a2, b2) = (a.clone(), b.clone());
    let h = harness_with(move |owner| FakeRelay {
        dms: vec![
            (vec![a2.clone(), owner.to_string()], json!({"channelId": CH_DEV, "hidden": false})),
            (vec![b2, owner.to_string(), a2], json!({"channelId": CH_INFRA, "hidden": true})),
        ],
        ..FakeRelay::default()
    });
    let owner = h.owner.public_key().to_hex();
    let ask = |others: String| format!("/api/dms?participants={others}");
    assert_eq!(get(&h.app, &ask(a.clone()), &[]).await.status, StatusCode::UNAUTHORIZED);
    let one = signed(&h, Method::GET, &ask(a.to_uppercase()), None).await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.error());
    assert_eq!(one.json(), json!({"channelId": CH_DEV, "hidden": false}));
    // Order does not matter (the hash sorts); a hidden DM says so.
    let two = signed(&h, Method::GET, &ask(format!("{a},{b}")), None).await;
    assert_eq!(two.json(), json!({"channelId": CH_INFRA, "hidden": true}));
    let missing = signed(&h, Method::GET, &ask(b.clone()), None).await;
    assert_eq!(missing.json(), json!({"channelId": null, "hidden": false}));
    let nine = (0..9).map(|n| format!("{n:064x}")).collect::<Vec<_>>().join(",");
    for bad in [String::new(), "xyz".into(), format!("{a},{a}"), format!("{a},{owner}"), nine] {
        let reply = signed(&h, Method::GET, &ask(bad.clone()), None).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn agents_report_the_real_unit_and_whether_it_can_restart() {
    let units = FakeUnits::with(&[
        ("buzz-isolated-agent-a", ENABLED),
        ("buzz-acp@fizz", DISABLED),
        ("buzz-acp@agent-b", FAILED),
        ("buzz-acp@nora", DISABLED),
        ("buzz-acp@old", ENABLED),
    ]);
    let h = harness_with_units(|_| FakeRelay::default(), units);
    write_agent(&h, "agent-a", &"f1".repeat(32), "");
    write_agent(&h, "agent-b", &"f2".repeat(32), "");
    write_agent(&h, "nora", &"f3".repeat(32), "");
    write_agent(&h, "old", &"f4".repeat(32), "BUZZ_UI_ARCHIVED=true\n");
    let reply = get(&h.app, "/api/agents", &[]).await;
    let agents: Vec<(String, String, bool, String)> = reply.json()["agents"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|a| {
            (
                a["name"].as_str().unwrap_or("").into(),
                a["unit"].as_str().unwrap_or("").into(),
                a["restartable"].as_bool().unwrap_or(false),
                a["activeState"].as_str().unwrap_or("").into(),
            )
        })
        .collect();
    assert_eq!(
        agents,
        vec![
            ("agent-a".into(), "buzz-isolated-agent-a".into(), true, "active".into()),
            ("agent-b".into(), "buzz-acp@agent-b".into(), true, "failed".into()),
            ("nora".into(), "buzz-acp@nora".into(), false, "inactive".into()),
            ("old".into(), "buzz-acp@old".into(), false, "active".into()),
        ]
    );
}

#[tokio::test]
async fn restart_refuses_everything_but_the_owner_before_running_anything() {
    let units = FakeUnits::with(&[("buzz-acp@agent-b", ENABLED)]);
    let h = harness_with_units(|_| FakeRelay::default(), units.clone());
    write_agent(&h, "agent-b", &"f2".repeat(32), "");
    let path = "/api/agents/agent-b/restart";
    let body = json!({});
    // "require sign-in" is off by default, and restart still needs the owner.
    let anonymous = post(&h.app, path, &[("x-buzz-triage", "1")], &body).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    for scope in ["view", "triage"] {
        let token = pair_device(&h, scope).await;
        let auth = format!("Device {token}");
        let reply = post(&h.app, path, &[("authorization", &auth), ("x-buzz-triage", "1")], &body).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{scope}");
    }
    let bearer = post(&h.app, path, &[("authorization", "Bearer x"), ("x-buzz-triage", "1")], &body).await;
    assert_eq!(bearer.status, StatusCode::FORBIDDEN);
    // A signature for another path or body does not carry over.
    let other = nostr_header(&h.owner, "/api/agents/other/restart", "POST", Some(b"{}"));
    let reply = post(&h.app, path, &[("authorization", &other)], &body).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    for bad in [r#"{"force":true}"#, "[]", "", "null"] {
        let reply = signed(&h, Method::POST, path, Some(bad)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert!(units.calls.lock().expect("calls").is_empty(), "refused requests never reach systemd");
}

#[tokio::test]
async fn restart_checks_the_agent_then_runs_one_fixed_unit_with_a_cooldown() {
    let units = FakeUnits::with(&[
        ("buzz-isolated-agent-a", ENABLED),
        ("buzz-acp@fizz", DISABLED),
        ("buzz-acp@agent-b", FAILED),
        ("buzz-acp@nora", DISABLED),
        ("buzz-acp@old", ENABLED),
    ]);
    let h = harness_with_units(|_| FakeRelay::default(), units.clone());
    write_agent(&h, "agent-a", &"f1".repeat(32), "");
    write_agent(&h, "agent-b", &"f2".repeat(32), "");
    write_agent(&h, "nora", &"f3".repeat(32), "");
    write_agent(&h, "old", &"f4".repeat(32), "BUZZ_UI_ARCHIVED=true\n");
    let restart = |name: &str| format!("/api/agents/{name}/restart");
    for (name, status) in [
        ("AgentB", StatusCode::BAD_REQUEST),
        ("ghost", StatusCode::NOT_FOUND),
        ("old", StatusCode::CONFLICT),
        ("nora", StatusCode::CONFLICT),
    ] {
        let reply = signed(&h, Method::POST, &restart(name), Some("{}")).await;
        assert_eq!(reply.status, status, "{name}: {}", reply.error());
    }
    assert!(units.restarts().is_empty());

    let fizz = signed(&h, Method::POST, &restart("agent-a"), Some("{}")).await;
    assert_eq!(fizz.status, StatusCode::OK, "{}", fizz.error());
    assert_eq!(fizz.json(), json!({"restarted": true, "name": "agent-a", "unit": "buzz-isolated-agent-a"}));
    let sol = signed(&h, Method::POST, &restart("agent-b"), Some("{}")).await;
    assert_eq!(sol.json()["unit"], "buzz-acp@agent-b", "a failed but enabled unit is the recovery case");
    let again = signed(&h, Method::POST, &restart("agent-a"), Some("{}")).await;
    assert_eq!(again.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(units.restarts(), vec!["buzz-isolated-agent-a".to_string(), "buzz-acp@agent-b".to_string()]);
}

#[tokio::test]
async fn one_restart_at_a_time() {
    struct Slow(Arc<FakeUnits>);
    impl hive_api::units::UnitControl for Slow {
        fn show<'a>(&'a self, unit: &'a str) -> futures_util::future::BoxFuture<'a, Result<String, String>> {
            self.0.show(unit)
        }
        fn restart<'a>(&'a self, unit: &'a str) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                self.0.restart(unit).await
            })
        }
    }
    let units = FakeUnits::with(&[("buzz-acp@agent-b", ENABLED), ("buzz-acp@luna", ENABLED)]);
    let h = harness_with_units(|_| FakeRelay::default(), Arc::new(Slow(units.clone())));
    write_agent(&h, "agent-b", &"f2".repeat(32), "");
    write_agent(&h, "luna", &"f5".repeat(32), "");
    let (first, second) = tokio::join!(signed(&h, Method::POST, "/api/agents/agent-b/restart", Some("{}")), async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        signed(&h, Method::POST, "/api/agents/luna/restart", Some("{}")).await
    });
    assert_eq!(first.status, StatusCode::OK, "{}", first.error());
    assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.error());
    assert_eq!(units.restarts(), vec!["buzz-acp@agent-b".to_string()]);
}
