//! `/api/history*` over HTTP, with a real local quota feed and roster file.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::routing::get as route;
use axum::{Json, Router};
use common::*;
use hive_api::config::Config;
use hive_api::jstime::{iso_ms, now_ms};
use hive_api::routes::router;
use hive_api::state::AppState;
use hive_api::usage::history::UsageHistory;
use serde_json::{json, Value};

const ROUTES: [&str; 3] = ["/api/history", "/api/history/summary", "/api/history/recommend"];

async fn state_with_feed(dir: &std::path::Path) -> AppState {
    let week_left = iso_ms(now_ms() + 84 * 3_600_000);
    let feed = json!({"providers": [
        {"id": "one", "label": "One", "status": "ok", "scope": "", "note": "private note", "metrics": [
            {"label": "Weekly", "unit": "percent", "value": 20, "resetsAt": week_left, "windowSeconds": 604800},
            {"label": "Weekly · Chat", "unit": "percent", "value": 5, "resetsAt": week_left, "windowSeconds": 604800},
            {"label": "Extra", "unit": "usd", "value": 3.5}
        ]},
        {"id": "two", "label": "Two", "status": "error", "scope": "", "note": "boom", "metrics": []}
    ]});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("feed");
    let address = listener.local_addr().expect("address");
    let app = Router::new().route("/feed", route(move || async move { Json(feed) }));
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    let roster = dir.join("roster.json");
    let agents = json!({
        "pools": {"one": {"title": "One", "provider": "one"}, "two": {"title": "Two", "provider": "two"}},
        "agents": [
            {"name": "B", "pubkey": id(2), "pool": "two", "fit": {"code": 1}, "_note": "private note"},
            {"name": "A", "pubkey": id(1), "pool": "one", "fit": {"code": 1}},
            {"name": "C1", "pubkey": id(3), "pool": "one", "fit": {}, "rank_quota": true},
            {"name": "C2", "pubkey": id(4), "pool": "one", "fit": {}}
        ]
    });
    std::fs::write(&roster, agents.to_string()).expect("roster");
    let mut config = Config::for_tests(dir.join("state"));
    config.usage_source_url = Some(format!("http://{address}/feed"));
    config.usage_source_token = Some("fixture-feed-token".into());
    config.agent_pools_file = Some(roster);
    AppState::new(config, Arc::new(FakeRelay::default()))
}

#[tokio::test]
async fn the_timer_saves_a_snapshot_and_the_routes_read_it() {
    let dir = tempfile::tempdir().expect("dir");
    let state = state_with_feed(dir.path()).await;
    let path = state.config.usage_history_path();
    UsageHistory::spawn(state.clone());
    let app = router(state);
    for _ in 0..200 {
        if path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let history = get(&app, "/api/history", &[]).await;
    assert_eq!(history.status, StatusCode::OK);
    let body = history.json();
    assert_eq!((body["snapshotMinutes"].clone(), body["nextSince"].clone()), (json!(10), Value::Null));
    let providers = &body["snapshots"][0]["providers"];
    assert_eq!(providers[0]["metrics"][0]["value"], json!(20));
    assert_eq!(providers[0]["metrics"][0]["windowSeconds"], json!(604800));
    assert!(providers[0]["metrics"][0]["resetsAt"].is_string());
    assert_eq!(providers[0]["metrics"][2]["unit"], json!("usd"));
    assert_eq!(providers[1], json!({"id": "two", "status": "error", "metrics": []}));
    let one = get(&app, "/api/history?provider=one", &[]).await.json();
    assert_eq!(one["snapshots"][0]["providers"].as_array().map(Vec::len), Some(1));
    let later = get(&app, "/api/history?since=2999-01-01T00:00:00Z", &[]).await.json();
    assert_eq!(later["snapshots"], json!([]));

    let summary = get(&app, "/api/history/summary?tz=Europe/Paris", &[]).await.json();
    assert_eq!((summary["timezone"].clone(), summary["snapshots"].clone()), (json!("Europe/Paris"), json!(1)));
    let windows = summary["providers"][0]["windows"].as_array().expect("windows");
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["projectedHeadroomAtReset"], json!(60));
    assert_eq!(windows[0]["projectionBasis"], json!("pace"));
    assert_eq!(windows[0]["burnPerHourByHour"].as_array().map(Vec::len), Some(24));

    let recommend = get(&app, "/api/history/recommend", &[]).await.json();
    let names: Vec<_> = recommend["agents"].as_array().expect("agents").iter().map(|a| a["name"].clone()).collect();
    assert_eq!(names, [json!("A"), json!("C1"), json!("B")]);
    assert_eq!(recommend["agents"][1]["fit"], json!({}));
    assert_eq!(recommend["agents"][1]["usableHeadroom"], json!(60));
    assert_eq!(recommend["notRanked"][0]["name"], json!("C2"));
    assert_eq!(recommend["agents"][0]["usableHeadroom"], json!(60));
    assert_eq!(recommend["agents"][2]["status"], json!("unknown"));

    for route in ROUTES {
        let text = get(&app, route, &[]).await.json().to_string();
        for hidden in ["private note", "boom", "fixture-feed-token", "127.0.0.1"] {
            assert!(!text.contains(hidden), "{route} shows {hidden}");
        }
    }
}

#[tokio::test]
async fn bad_input_and_missing_setup_are_plain_answers() {
    let h = harness(FakeRelay::default());
    assert_eq!(get(&h.app, "/api/history?since=yesterday", &[]).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&h.app, "/api/history/summary?tz=Nowhere", &[]).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&h.app, "/api/history/recommend", &[]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&h.app, "/api/history", &[]).await.json()["snapshots"], json!([]));
    assert_eq!(get(&h.app, "/api/history/summary", &[]).await.json()["providers"], json!([]));
}

#[tokio::test]
async fn the_routes_follow_the_sign_in_setting_and_cannot_write() {
    let h = harness_requiring_auth();
    for route in ROUTES {
        assert_eq!(get(&h.app, route, &[]).await.status, StatusCode::UNAUTHORIZED, "{route}");
        let post = send(&h.app, request(axum::http::Method::POST, route, &[], None)).await;
        assert_ne!(post.status, StatusCode::OK, "{route}");
    }
    let open = harness(FakeRelay::default());
    let post = send(&open.app, request(axum::http::Method::POST, "/api/history", &[], None)).await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED);
}
