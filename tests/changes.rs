mod common;
use axum::http::StatusCode;
use common::*;
use serde_json::json;

#[tokio::test]
async fn notifications_hold_until_triage_changes_and_share_cached_samples() {
    let h = harness(FakeRelay::default());
    let initial = h.state.changes.sample(&h.state).await.unwrap();
    let again = h.state.changes.sample(&h.state).await.unwrap();
    assert_eq!(initial.working.generated_at, again.working.generated_at);
    let wait_state = h.state.clone();
    let cursor = initial.cursor.clone();
    let waiter = tokio::spawn(async move { wait_state.changes.wait(&wait_state, &cursor).await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!waiter.is_finished(), "unchanged state must not repeatedly refresh clients");
    hive_api::state_file::write_json_atomic(&h.state.config.triage_store_path(), &json!({"revision": 7}))
        .await
        .unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await.unwrap().unwrap();
    assert_ne!(next.cursor, initial.cursor);
    assert_ne!(next.data_cursor, initial.data_cursor);
    let response = get(&h.app, "/api/changes?cursor=bad", &[]).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
}
