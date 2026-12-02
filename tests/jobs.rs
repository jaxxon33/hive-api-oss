//! Jobs controls cannot inherit triage device capabilities.
mod common;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;

#[tokio::test]
async fn anonymous_and_devices_cannot_toggle_jobs() {
    let h = harness(FakeRelay::default());
    let path = "/api/jobs/unlisted/enabled";
    let body = json!({"enabled":false});
    let anonymous = send(&h.app, request(Method::POST, path, &[("x-buzz-triage", "1")], Some(&body))).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    for scope in ["view", "triage"] {
        let token = pair_device(&h, scope).await;
        let auth = format!("Device {token}");
        let read = send(&h.app, request(Method::GET, "/api/jobs", &[("authorization", &auth)], None)).await;
        assert_eq!(read.status, StatusCode::OK);
        assert_eq!(read.json()["configured"], false);
        let denied =
            send(&h.app, request(Method::POST, path, &[("authorization", &auth), ("x-buzz-triage", "1")], Some(&body)))
                .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN);
    }
}
#[tokio::test]
async fn owner_signatures_bind_exact_path_boolean_body_and_single_use() {
    let h = harness(FakeRelay::default());
    let read = send(&h.app, request(Method::GET, "/api/jobs", &[], None)).await;
    assert_eq!(read.status, StatusCode::UNAUTHORIZED);
    let path = "/api/jobs/unlisted/enabled";
    for (body, status) in
        [(json!({"enabled":false}), StatusCode::NOT_FOUND), (json!({"enabled":"false"}), StatusCode::BAD_REQUEST)]
    {
        let bytes = body.to_string();
        let auth = nostr_header(&h.owner, path, "POST", Some(bytes.as_bytes()));
        let reply = send(&h.app, request(Method::POST, path, &[("authorization", &auth)], Some(&body))).await;
        assert_eq!(reply.status, status, "{}", reply.error());
        let replay = send(&h.app, request(Method::POST, path, &[("authorization", &auth)], Some(&body))).await;
        assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    }
}
