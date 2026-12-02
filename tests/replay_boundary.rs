//! Single-use NIP-98 events at the edges of the freshness window. A replay
//! entry must outlive the event's own ±60s validity, including future-dated
//! events (regression reported in review by Sol).

use hive_api::auth::nip98::{consume_nip98_event, verify_request_event, RequestFacts};
use hive_api::auth::session::{create_session, LOGIN_PATH};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

const ORIGIN: &str = "https://hive.example.test";
const FIRST_MS: i64 = 1_800_000_000_000;

fn signed(keys: &Keys, created_secs: i64, url: &str, method: &str) -> serde_json::Value {
    let tags = vec![Tag::parse(["u", url]).unwrap(), Tag::parse(["method", method]).unwrap()];
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(created_secs as u64))
        .sign_with_keys(keys)
        .unwrap();
    serde_json::to_value(event).unwrap()
}

#[tokio::test]
async fn future_dated_request_auth_cannot_be_replayed_while_still_fresh() {
    let keys = Keys::generate();
    let owner = keys.public_key().to_hex();
    let origins = vec![ORIGIN.to_string()];
    let url = format!("{ORIGIN}/api/auth/devices");
    let raw = signed(&keys, FIRST_MS / 1000 + 60, &url, "GET");
    let request = RequestFacts { method: "GET", path_and_query: "/api/auth/devices", body: b"" };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("auth.json");

    let event = verify_request_event(&raw, &owner, &origins, &request, FIRST_MS).unwrap();
    consume_nip98_event(&event.id, event.created_at, &file, FIRST_MS).await.unwrap();

    // Every instant at which the signature is still fresh must see the replay.
    for offset_ms in [1_000, 60_000, 119_999, 120_000, 120_999] {
        let at = FIRST_MS + offset_ms;
        if verify_request_event(&raw, &owner, &origins, &request, at).is_ok() {
            assert!(
                consume_nip98_event(&event.id, event.created_at, &file, at).await.is_err(),
                "still-fresh auth accepted twice at +{offset_ms}ms"
            );
        }
    }
    // Once the signature itself is stale, the request is refused regardless.
    assert!(verify_request_event(&raw, &owner, &origins, &request, FIRST_MS + 121_000).is_err());
}

#[tokio::test]
async fn future_dated_sign_in_event_cannot_be_replayed_while_still_fresh() {
    let keys = Keys::generate();
    let owner = keys.public_key().to_hex();
    let origins = vec![ORIGIN.to_string()];
    let raw = signed(&keys, FIRST_MS / 1000 + 60, &format!("{ORIGIN}{LOGIN_PATH}"), "POST");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("auth.json");

    create_session(&raw, "test", &owner, &origins, &file, FIRST_MS).await.unwrap();
    for offset_ms in [60_000, 120_000, 120_999] {
        let replay = create_session(&raw, "test", &owner, &origins, &file, FIRST_MS + offset_ms).await;
        assert!(replay.is_err(), "sign-in event reused at +{offset_ms}ms");
    }
}
