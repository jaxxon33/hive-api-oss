//! Coverage tests for push routes/service, hosted proxy routes, S3 media reader,
//! thread title worker, recurring jobs inventory, setup claim/admin flow,
//! ephemeral working entries, and secret-redacting errors.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{any, get as axum_get, post as axum_post};
use axum::Router;
use common::{get, harness_requiring_auth, id, nostr_header, pair_device, post, send, FakeRelay, CH_DEV, ORIGIN};
use hive_api::config::Config;
use hive_api::error::{redact_secret_values, ApiError, Error};
use hive_api::jobs::{parse_inventory, JobsService};
use hive_api::jstime::iso_ms;
use hive_api::media::{content_type_for_ext, raster_type, MediaStore, S3Media, S3Settings, MAX_MEDIA_BYTES};
use hive_api::push::{
    alert_body, fcm_data, forget_unpaired, push_path, send_all, update_file, valid_device_token, valid_fcm_token,
    Alert, Apns, ApnsSettings, Fcm, FcmSettings, OpenThread, Outgoing, PushDevice, PushEnvironment, PushService,
    PushSound, SendError,
};
use hive_api::routes::hosted_routes::{hosted_capabilities, AgentdClient};
use hive_api::routes::router;
use hive_api::setup::{
    check_code, init_install_key, install_pubkey, issue_claim_code, normalize_code, read_owner, relay_admin_from_env,
    setup_router, ClaimRecord, HttpRelayAdmin, RelayAdmin, SetupPaths, SetupState,
};
use hive_api::state::AppState;
use hive_api::titles::{clean_title, read_saved_titles, thread_prompt, titles_path, TitleService, TITLE_MAX_CHARS};
use hive_api::triage::model::{ChannelPriority, TriageCounts, TriagePayload, TriageStatus, TriageThread};
use hive_api::working::{entries_from_rows, snapshot as working_snapshot};
use http_body_util::BodyExt;
use nostr::Keys;
use serde_json::{json, Value};
use tokio::sync::Notify;

const CSRF: (&str, &str) = ("x-buzz-triage", "1");

async fn spawn_axum(app: Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

fn custom_state(dir: &tempfile::TempDir, owner: &Keys, relay: FakeRelay, adjust: impl FnOnce(&mut Config)) -> AppState {
    let mut config = Config::for_tests(dir.path().join("state"));
    config.owner_pubkey = owner.public_key().to_hex();
    config.public_origins = vec![ORIGIN.to_string()];
    config.agents_dir = dir.path().join("agents");
    config.home = dir.path().join("home");
    adjust(&mut config);
    AppState::new(config, Arc::new(relay))
}

async fn post_raw(app: &Router, uri: &str, headers: &[(&str, &str)], raw: &'static str) -> common::Reply {
    let mut builder = Request::builder().method(Method::POST).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    send(app, builder.body(Body::from(raw)).expect("request")).await
}

// ---------------------------------------------------------------------------
// Push routes & Push service (src/routes/push_routes.rs + src/push.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn push_routes_validate_auth_tokens_and_device_lifecycle() {
    let h = harness_requiring_auth();
    let paired_token = pair_device(&h, "view").await;
    // Bearer credentials are refused on push routes; native devices authenticate with the Device scheme.
    let bad_bearer = format!("Bearer {paired_token}");
    assert_eq!(
        post(
            &h.app,
            "/api/push/register",
            &[("authorization", bad_bearer.as_str())],
            &json!({"token": "aa".repeat(32)})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    let device_auth = format!("Device {paired_token}");
    let device_headers = [("authorization", device_auth.as_str())];

    // Unauthenticated callers are refused across all push routes.
    assert_eq!(
        post(&h.app, "/api/push/register", &[CSRF], &json!({"token": "aa".repeat(32)})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&h.app, "/api/push/unregister", &[CSRF], &json!({"token": "aa".repeat(32)})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(post(&h.app, "/api/push/test", &[CSRF], &json!({})).await.status, StatusCode::UNAUTHORIZED);

    // Malformed bodies and invalid device tokens return 400.
    assert_eq!(post_raw(&h.app, "/api/push/register", &device_headers, "{bad").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(post_raw(&h.app, "/api/push/unregister", &device_headers, "{bad").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        post(&h.app, "/api/push/register", &device_headers, &json!({"token": "not-hex", "environment": "sandbox"}))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(&h.app, "/api/push/register", &device_headers, &json!({"token": "short", "environment": "fcm"}))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );

    // APNs hex tokens are normalized to lowercase; blank deviceName defaults to "device".
    let apns_upper = "AB".repeat(32);
    let apns_lower = apns_upper.to_lowercase();
    let reg_apns = post(
        &h.app,
        "/api/push/register",
        &device_headers,
        &json!({"token": format!("  {apns_upper}  "), "deviceName": "   "}),
    )
    .await;
    assert_eq!(reg_apns.status, StatusCode::OK);
    assert_eq!(reg_apns.json(), json!({"ok": true, "enabled": false}));

    // Owner NIP-98 registers an FCM token (case preserved) with >80 char deviceName truncated.
    let fcm_token = "FcmToken_CaseSensitive-1234567890:abcdefGHIJ";
    let long_name = "x".repeat(120);
    let fcm_body = json!({"token": fcm_token, "environment": "fcm", "deviceName": long_name}).to_string();
    let owner_auth = nostr_header(&h.owner, "/api/push/register", "POST", Some(fcm_body.as_bytes()));
    let reg_fcm = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/push/register")
            .header("authorization", owner_auth)
            .body(Body::from(fcm_body))
            .expect("req"),
    )
    .await;
    assert_eq!(reg_fcm.status, StatusCode::OK);

    // Verify persisted shape on disk.
    let stored = update_file(&push_path(&h.state), |f| f.devices.clone()).await.expect("push file");
    let apns_dev = stored.get(&apns_lower).expect("apns lowercase stored");
    assert_eq!(apns_dev.device_name, "device");
    assert_eq!(apns_dev.environment, PushEnvironment::Sandbox);
    assert!(apns_dev.hive_device_id.is_some());

    let fcm_dev = stored.get(fcm_token).expect("fcm exact case stored");
    assert_eq!(fcm_dev.device_name.chars().count(), 80);
    assert_eq!(fcm_dev.environment, PushEnvironment::Fcm);
    assert!(fcm_dev.hive_device_id.is_none());

    // Push test returns 503 when neither APNs nor FCM is configured.
    let test_reply = post(&h.app, "/api/push/test", &device_headers, &json!({})).await;
    assert_eq!(test_reply.status, StatusCode::SERVICE_UNAVAILABLE);

    // Unregister removes APNs case-insensitively and returns removed=false on repeat.
    let unreg_1 = post(&h.app, "/api/push/unregister", &device_headers, &json!({"token": apns_upper})).await;
    assert_eq!(unreg_1.status, StatusCode::OK);
    assert_eq!(unreg_1.json(), json!({"ok": true, "removed": true}));
    let unreg_2 = post(&h.app, "/api/push/unregister", &device_headers, &json!({"token": apns_lower})).await;
    assert_eq!(unreg_2.json(), json!({"ok": true, "removed": false}));

    // Unregister removes FCM exact match.
    let unreg_fcm = post(&h.app, "/api/push/unregister", &device_headers, &json!({"token": fcm_token})).await;
    assert_eq!(unreg_fcm.json(), json!({"ok": true, "removed": true}));
}

#[tokio::test]
async fn push_service_forgets_revoked_devices_fails_closed_on_corrupt_auth_and_validates_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let owner = Keys::generate();
    let state = custom_state(&dir, &owner, FakeRelay::default(), |c| {
        c.require_auth = true;
    });

    // Seed one revoked paired device and one owner-owned device in push.json.
    let revoked_tok = "11".repeat(32);
    let owner_tok = "22".repeat(32);
    update_file(&push_path(&state), |file| {
        file.devices.insert(
            revoked_tok.clone(),
            PushDevice {
                environment: PushEnvironment::Production,
                device_name: "Old phone".into(),
                hive_device_id: Some("revoked-dev-id".into()),
                registered_at: iso_ms(1_700_000_000_000),
            },
        );
        file.devices.insert(
            owner_tok.clone(),
            PushDevice {
                environment: PushEnvironment::Fcm,
                device_name: "Owner phone".into(),
                hive_device_id: None,
                registered_at: iso_ms(1_700_000_000_000),
            },
        );
    })
    .await
    .expect("seed push");

    // Empty auth store drops the revoked device while keeping owner registration.
    let remaining = forget_unpaired(&state).await.expect("forget_unpaired");
    assert!(!remaining.contains_key(&revoked_tok));
    assert!(remaining.contains_key(&owner_tok));

    // send_all returns 0 cleanly when no push provider is enabled.
    let alert = json!({"aps": {"alert": {"title": "Hive", "body": "Hi"}}});
    let fcm_map = BTreeMap::from([("kind".to_string(), "test".to_string())]);
    assert_eq!(send_all(&state, Outgoing { apns: &alert, fcm: Some(&fcm_map), collapse_id: None }).await, 0);

    // Corrupt auth store causes send_all to fail closed (sent == 0).
    let auth_path = state.config.auth_store_path();
    std::fs::create_dir_all(auth_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&auth_path, "{corrupt json").expect("write corrupt");
    assert_eq!(send_all(&state, Outgoing { apns: &alert, fcm: Some(&fcm_map), collapse_id: None }).await, 0);

    // Key validation and APNs environment guard.
    assert!(Apns::new(ApnsSettings {
        key_file: dir.path().join("missing.p8"),
        key_id: "KEY1234567".into(),
        team_id: "TEAM123456".into(),
        topic: "test.example.hive".into(),
    })
    .is_err());

    let bad_pem = dir.path().join("bad.p8");
    std::fs::write(&bad_pem, "not a pem").expect("write bad pem");
    assert!(Apns::new(ApnsSettings {
        key_file: bad_pem,
        key_id: "KEY1234567".into(),
        team_id: "TEAM123456".into(),
        topic: "test.example.hive".into(),
    })
    .is_err());

    // Generate a real ephemeral P-256 PKCS#8 key in memory for Apns::new.
    use p256::pkcs8::EncodePrivateKey;
    let signing_key = p256::ecdsa::SigningKey::from_slice(&[7u8; 32]).expect("p256 key");
    let valid_pem = dir.path().join("valid.p8");
    std::fs::write(&valid_pem, signing_key.to_pkcs8_pem(p256::pkcs8::LineEnding::LF).expect("pem").as_str())
        .expect("write pem");
    let apns = Apns::new(ApnsSettings {
        key_file: valid_pem,
        key_id: "KEY1234567".into(),
        team_id: "TEAM123456".into(),
        topic: "test.example.hive".into(),
    })
    .expect("valid apns");
    let wrong_env = apns.send("tok", PushEnvironment::Fcm, &alert, None).await;
    assert!(matches!(wrong_env, Err(SendError::Other(msg)) if msg.contains("not an APNs device")));

    assert!(Fcm::new(FcmSettings { service_account_file: dir.path().join("missing.json") }).is_err());

    // PushService::spawn logs and exits cleanly when neither provider is valid/configured.
    let bad_state = custom_state(&dir, &owner, FakeRelay::default(), |c| {
        c.apns = Some(ApnsSettings {
            key_file: dir.path().join("nope.p8"),
            key_id: "K".into(),
            team_id: "T".into(),
            topic: "x".into(),
        });
        c.fcm = Some(FcmSettings { service_account_file: dir.path().join("nope.json") });
    });
    PushService::spawn(bad_state.clone());
    assert!(!bad_state.push.enabled(PushEnvironment::Sandbox));
    assert!(!bad_state.push.enabled(PushEnvironment::Fcm));

    // Token and payload helper edge checks.
    assert!(valid_device_token(&"ab".repeat(32)));
    assert!(!valid_device_token(&"ab".repeat(31)));
    assert!(!valid_device_token(&"zz".repeat(32)));
    assert!(valid_fcm_token("abcDEF0123456789:_-token_value_long_enough"));
    assert!(!valid_fcm_token("has space in token value 1234567890"));
    assert!(!valid_fcm_token("too-short"));

    let sample_alert = Alert {
        title: "Need review".into(),
        body: "Please check this".into(),
        sound: PushSound::NeedsYou,
        open: Some(OpenThread {
            channel_id: CH_DEV.into(),
            channel_name: "general".into(),
            root_id: id(9),
            last_id: id(10),
            last_at: "2026-10-10T00:00:00.000Z".into(),
        }),
    };
    let apns_payload = alert_body(&sample_alert, 3);
    assert_eq!(apns_payload["aps"]["badge"], 3);
    assert_eq!(apns_payload["aps"]["sound"], "hive_needs_you.wav");
    let fcm_payload = fcm_data(&sample_alert, 3);
    assert_eq!(fcm_payload.get("sound").map(String::as_str), Some("needs_you"));
    assert_eq!(fcm_payload.get("badge").map(String::as_str), Some("3"));
    let summary_alert = Alert { title: "Hive".into(), body: "2 items".into(), sound: PushSound::Done, open: None };
    assert_eq!(alert_body(&summary_alert, 2)["aps"]["sound"], "hive_done.wav");
    assert_eq!(fcm_data(&summary_alert, 2).get("sound").map(String::as_str), Some("done"));
}

// ---------------------------------------------------------------------------
// Hosted routes (src/routes/hosted_routes.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hosted_proxy_enforces_owner_auth_allowlist_and_response_limits() {
    type SeenRequests = Arc<Mutex<Vec<(String, String, String, String)>>>;
    let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen.clone();

    let mock_agentd = Router::new()
        .route(
            "/capabilities",
            axum_get(|| async { axum::Json(json!({ "capabilities": ["agents-v1"], "providerKinds": ["openai"] })) }),
        )
        .route(
            "/agents/huge-reply",
            axum_get(|| async {
                let oversized = vec![b'a'; 2 * 1024 * 1024 + 64];
                (StatusCode::OK, oversized)
            }),
        )
        .fallback(any(
            move |AxumState(log): AxumState<SeenRequests>,
                  method: Method,
                  uri: axum::http::Uri,
                  headers: HeaderMap,
                  body: axum::body::Bytes| async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                log.lock().expect("log").push((
                    method.to_string(),
                    uri.to_string(),
                    auth,
                    String::from_utf8_lossy(&body).to_string(),
                ));
                (StatusCode::CREATED, axum::Json(json!({ "forwarded": uri.path() }))).into_response()
            },
        ))
        .with_state(seen_clone);
    let addr = spawn_axum(mock_agentd).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let owner = Keys::generate();

    // 1. Feature off (agentd == None): owner receives 404, capabilities report unavailable.
    let off_state = custom_state(&dir, &owner, FakeRelay::default(), |c| c.require_auth = true);
    let off_app = router(off_state.clone());
    assert_eq!(hosted_capabilities(&off_state).await, json!({ "available": false }));
    let auth_off = nostr_header(&owner, "/api/hosted/agents/off-check", "GET", None);
    let off_reply = get(&off_app, "/api/hosted/agents/off-check", &[("authorization", auth_off.as_str())]).await;
    assert_eq!(off_reply.status, StatusCode::NOT_FOUND);
    assert!(off_reply.error().contains("not set up"));

    // 2. Feature on with mock agentd.
    let mut on_state = custom_state(&dir, &owner, FakeRelay::default(), |c| c.require_auth = true);
    on_state.agentd = Some(Arc::new(AgentdClient {
        base_url: format!("http://{addr}"),
        token: "secret-agentd-token".into(),
        client: reqwest::Client::new(),
    }));
    let on_app = router(on_state.clone());

    // Capabilities endpoint reports available.
    let caps = hosted_capabilities(&on_state).await;
    assert_eq!(caps["available"], true);
    assert_eq!(caps["capabilities"], json!(["agents-v1"]));

    // Unauthenticated requests are rejected.
    assert_eq!(get(&on_app, "/api/hosted/agents", &[]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&on_app, "/api/hosted/agents", &[CSRF], &json!({})).await.status, StatusCode::UNAUTHORIZED);

    // Paired devices (even triage scope) cannot read or write hosted routes.
    let h_pair = common::Harness {
        app: on_app.clone(),
        state: on_state.clone(),
        owner: owner.clone(),
        dir: tempfile::tempdir().expect("d"),
    };
    let device_tok = pair_device(&h_pair, "triage").await;
    let bearer = format!("Device {device_tok}");
    assert_eq!(
        get(&on_app, "/api/hosted/agents", &[("authorization", bearer.as_str())]).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&on_app, "/api/hosted/agents", &[("authorization", bearer.as_str())], &json!({})).await.status,
        StatusCode::FORBIDDEN
    );

    // Disallowed path and query strings are refused before hitting agentd.
    let bad_path_auth = nostr_header(&owner, "/api/hosted/health", "GET", None);
    assert_eq!(
        get(&on_app, "/api/hosted/health", &[("authorization", bad_path_auth.as_str())]).await.status,
        StatusCode::NOT_FOUND
    );
    let query_auth = nostr_header(&owner, "/api/hosted/agents?x=1", "GET", None);
    assert_eq!(
        get(&on_app, "/api/hosted/agents?x=1", &[("authorization", query_auth.as_str())]).await.status,
        StatusCode::NOT_FOUND
    );

    // Allowed GET and POST forward bearer token and body, preserving status & no-store headers.
    let get_auth = nostr_header(&owner, "/api/hosted/agents", "GET", None);
    let get_res = get(&on_app, "/api/hosted/agents", &[("authorization", get_auth.as_str())]).await;
    assert_eq!(get_res.status, StatusCode::CREATED);
    assert_eq!(get_res.headers.get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    assert_eq!(get_res.headers.get("x-content-type-options").and_then(|v| v.to_str().ok()), Some("nosniff"));
    assert_eq!(get_res.json(), json!({ "forwarded": "/agents" }));

    let post_body = json!({ "action": "start" }).to_string();
    let post_auth = nostr_header(&owner, "/api/hosted/agents/bot-1/start", "POST", Some(post_body.as_bytes()));
    let post_res = send(
        &on_app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/hosted/agents/bot-1/start")
            .header("authorization", post_auth)
            .body(Body::from(post_body.clone()))
            .expect("req"),
    )
    .await;
    assert_eq!(post_res.status, StatusCode::CREATED);

    {
        let calls = seen.lock().expect("seen");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].2, "Bearer secret-agentd-token");
        assert_eq!(calls[1].0, "POST");
        assert_eq!(calls[1].1, "/agents/bot-1/start");
        assert_eq!(calls[1].3, post_body);
    }

    // Oversized response (> 2 MiB) returns 502.
    let huge_auth = nostr_header(&owner, "/api/hosted/agents/huge-reply", "GET", None);
    let huge_res = get(&on_app, "/api/hosted/agents/huge-reply", &[("authorization", huge_auth.as_str())]).await;
    assert_eq!(huge_res.status, StatusCode::BAD_GATEWAY);

    // Unreachable agentd returns 502.
    let mut down_state = custom_state(&dir, &owner, FakeRelay::default(), |c| c.require_auth = true);
    down_state.agentd = Some(Arc::new(AgentdClient {
        base_url: "http://127.0.0.1:9".into(),
        token: "tok".into(),
        client: reqwest::Client::new(),
    }));
    let down_app = router(down_state);
    let down_auth = nostr_header(&owner, "/api/hosted/providers", "GET", None);
    let down_res = get(&down_app, "/api/hosted/providers", &[("authorization", down_auth.as_str())]).await;
    assert_eq!(down_res.status, StatusCode::BAD_GATEWAY);
}

// ---------------------------------------------------------------------------
// Media S3 client & MIME helpers (src/media.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s3_media_fetches_presigned_objects_handles_errors_and_enforces_size_limit() {
    let seen_queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = seen_queries.clone();

    let s3_mock = Router::new()
        .route(
            "/media-bucket/ok.png",
            axum_get(move |uri: axum::http::Uri| {
                let seen_clone = seen_clone.clone();
                async move {
                    seen_clone.lock().expect("q").push(uri.query().unwrap_or("").to_string());
                    (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "image/png")], vec![137u8, 80, 78, 71])
                }
            }),
        )
        .route("/media-bucket/missing.png", axum_get(|| async { StatusCode::NOT_FOUND }))
        .route("/media-bucket/error.png", axum_get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
        .route(
            "/media-bucket/too-big.png",
            axum_get(|| async {
                // Report Content-Length above MAX_MEDIA_BYTES; client rejects before reading body.
                let mut res = axum::response::Response::new(Body::empty());
                *res.status_mut() = StatusCode::OK;
                res.headers_mut().insert(
                    axum::http::header::CONTENT_LENGTH,
                    (MAX_MEDIA_BYTES + 1).to_string().parse().expect("header"),
                );
                res
            }),
        );
    let addr = spawn_axum(s3_mock).await;

    // Invalid endpoint URL fails cleanly.
    assert!(S3Media::new(&S3Settings {
        endpoint: "not a url".into(),
        bucket: "media-bucket".into(),
        region: "us-east-1".into(),
        access_key: "ak".into(),
        secret_key: "sk".into(),
    })
    .is_err());

    let store = S3Media::new(&S3Settings {
        endpoint: format!("http://{addr}"),
        bucket: "media-bucket".into(),
        region: "us-east-1".into(),
        access_key: "test-access".into(),
        secret_key: "test-secret".into(),
    })
    .expect("s3 media");

    let blob = store.get("ok.png").await.expect("get ok").expect("some blob");
    assert_eq!(blob.bytes, vec![137, 80, 78, 71]);
    assert_eq!(blob.content_type, "image/png");
    assert!(seen_queries.lock().expect("q")[0].contains("X-Amz-Signature="));

    assert_eq!(store.get("missing.png").await.expect("404 -> None"), None);
    assert!(store.get("error.png").await.unwrap_err().0.contains("500"));
    // Raw TCP server advertises Content-Length > MAX_MEDIA_BYTES so reqwest passes it through.
    let big_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind big");
    let big_addr = big_listener.local_addr().expect("big addr");
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut sock, _)) = big_listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_MEDIA_BYTES + 1
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let big_store = S3Media::new(&S3Settings {
        endpoint: format!("http://{big_addr}"),
        bucket: "media-bucket".into(),
        region: "us-east-1".into(),
        access_key: "test-access".into(),
        secret_key: "test-secret".into(),
    })
    .expect("big s3");
    assert!(big_store.get("too-big.png").await.unwrap_err().0.contains("too large"));

    let unreachable = S3Media::new(&S3Settings {
        endpoint: "http://127.0.0.1:9".into(),
        bucket: "media-bucket".into(),
        region: "us-east-1".into(),
        access_key: "ak".into(),
        secret_key: "sk".into(),
    })
    .expect("s3 unreachable");
    assert!(unreachable.get("ok.png").await.unwrap_err().0.contains("unreachable"));

    // Extension and raster MIME mappings.
    for (ext, expected) in [
        ("png", Some("image/png")),
        ("jpg", Some("image/jpeg")),
        ("jpeg", Some("image/jpeg")),
        ("gif", Some("image/gif")),
        ("webp", Some("image/webp")),
        ("heic", Some("image/heic")),
        ("avif", Some("image/avif")),
        ("svg", None),
    ] {
        assert_eq!(content_type_for_ext(ext), expected, "{ext}");
    }
    for (mime, expected) in [
        ("image/jpeg", Some("image/jpeg")),
        ("image/jpg", Some("image/jpeg")),
        ("image/gif", Some("image/gif")),
        ("image/webp", Some("image/webp")),
        ("image/heic", Some("image/heic")),
        ("image/heif", Some("image/heif")),
        ("image/avif", Some("image/avif")),
        ("image/bmp", Some("image/bmp")),
        ("image/tiff", Some("image/tiff")),
        ("image/svg+xml", None),
    ] {
        assert_eq!(raster_type(mime), expected, "{mime}");
    }
}

// ---------------------------------------------------------------------------
// Thread title worker, sanitization, and persistence (src/titles.rs)
// ---------------------------------------------------------------------------

fn sample_thread(root_id: String, status: TriageStatus, last_at: String) -> TriageThread {
    TriageThread {
        root_id: root_id.clone(),
        channel_id: CH_DEV.into(),
        channel_name: "general".into(),
        channel_type: "public".into(),
        title: None,
        root_at: last_at.clone(),
        root_snippet: "hello".into(),
        root_pubkey: id(1),
        last_id: root_id,
        last_at,
        last_pubkey: id(2),
        last_snippet: "reply".into(),
        owner_last_at: None,
        mention_last_id: None,
        mention_last_at: None,
        report_kind: None,
        open_ask: None,
        assignees: vec![],
        assignee_done_at: None,
        count: 2,
        status,
        warm: false,
        last_label: "Bob".into(),
        root_label: "Alice".into(),
        assignee_labels: vec![],
        priority: ChannelPriority::Normal,
        settled_at: None,
        snooze_until: None,
        pinned: false,
        follow_up: None,
        waiting: None,
        proposal: None,
    }
}

#[tokio::test]
async fn title_service_applies_generates_persists_and_backs_off_on_failures() {
    let dir = tempfile::tempdir().expect("tempdir");
    let owner = Keys::generate();
    let root_ok = id(101);
    let root_old_settled = id(102);
    let root_preloaded = id(103);

    // Mock OpenAI-compatible server returning /models and /chat/completions.
    let model_hits = Arc::new(AtomicUsize::new(0));
    let model_hits_c = model_hits.clone();
    let llm_app = Router::new()
        .route(
            "/models",
            axum_get(move || {
                let model_hits_c = model_hits_c.clone();
                async move {
                    model_hits_c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({ "data": [{ "id": "local-test-model" }] }))
                }
            }),
        )
        .route(
            "/chat/completions",
            axum_post(|| async {
                axum::Json(json!({
                    "choices": [{ "message": { "content": "<think>plan</think>\nTitle: \"Fix relay TLS certs.\"" } }]
                }))
            }),
        );
    let llm_addr = spawn_axum(llm_app).await;

    let relay = FakeRelay {
        events: vec![json!({
            "id": root_ok,
            "pubkey": owner.public_key().to_hex(),
            "replyTo": Value::Null,
            "createdAt": "2026-10-10T00:00:00.000Z",
            "content": "Let us renew the relay TLS certificates before Friday.",
            "tags": []
        })],
        ..Default::default()
    };

    let state = custom_state(&dir, &owner, relay, |c| {
        c.titles_enabled = true;
        c.openai_compat_base_url = format!("http://{llm_addr}");
        c.title_model = String::new();
    });

    // Pre-write one saved title at the exact titles_path(&state).
    let pre_path = titles_path(&state);
    assert!(read_saved_titles(&pre_path).await.expect("missing -> empty").is_empty());
    std::fs::create_dir_all(pre_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &pre_path,
        json!({ "titles": { &root_preloaded: { "title": "Existing saved title", "count": 3, "at": "2026-10-01T00:00:00.000Z" } } }).to_string(),
    )
    .expect("seed titles");
    assert_eq!(read_saved_titles(&pre_path).await.expect("read").len(), 1);

    // Corrupt file fails read_saved_titles cleanly.
    let bad_path = dir.path().join("bad_titles.json");
    std::fs::write(&bad_path, "{invalid").expect("write bad");
    assert!(read_saved_titles(&bad_path).await.is_err());

    TitleService::spawn(state.clone());

    // Wait briefly for initial titles.json load, then apply to payload.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let now = 1_791_000_000_000i64;
    let mut payload = TriagePayload {
        revision: 1,
        generated_at: iso_ms(now),
        needs_you: 2,
        counts: TriageCounts::default(),
        threads: vec![
            sample_thread(root_preloaded.clone(), TriageStatus::NeedsYou, iso_ms(now)),
            sample_thread(root_old_settled.clone(), TriageStatus::Settled, iso_ms(now - 5 * 86_400_000)),
            sample_thread(root_ok.clone(), TriageStatus::NeedsYou, iso_ms(now)),
        ],
        channels: vec![],
        seeds: vec![],
    };
    state.titles.apply(&mut payload, now);
    assert_eq!(payload.threads[0].title.as_deref(), Some("Existing saved title"));
    assert_eq!(payload.threads[2].title, None);

    // Poll until the background worker titles root_ok and writes titles.json.
    let mut persisted = BTreeMap::new();
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        persisted = read_saved_titles(&titles_path(&state)).await.unwrap_or_default();
        if persisted.contains_key(&root_ok) {
            break;
        }
    }
    assert_eq!(persisted.get(&root_ok).map(|e| e.title.as_str()), Some("Fix relay TLS certs"));
    assert!(!persisted.contains_key(&root_old_settled), "old settled threads are skipped");
    assert_eq!(model_hits.load(Ordering::SeqCst), 1);

    // Second apply attaches the generated title from memory.
    state.titles.apply(&mut payload, now);
    assert_eq!(payload.threads[2].title.as_deref(), Some("Fix relay TLS certs"));

    // clean_title & thread_prompt edge cases.
    assert_eq!(clean_title("title: 'Short name!!!'").as_deref(), Some("Short name"));
    assert_eq!(clean_title("</think>raw<think>").as_deref(), Some("</think>raw<think>"));
    let unbroken = "a".repeat(TITLE_MAX_CHARS + 25);
    assert_eq!(clean_title(&unbroken).expect("clipped").chars().count(), TITLE_MAX_CHARS);
    assert_eq!(clean_title("...:::!!!"), None);
    assert!(thread_prompt("general", &[]).is_empty());

    // Failed model completion backs off cleanly and handles corrupt initial titles.json.
    let fail_dir = tempfile::tempdir().expect("fail dir");
    let fail_hits = Arc::new(AtomicUsize::new(0));
    let fail_hits_c = fail_hits.clone();
    let fail_llm = Router::new().route(
        "/chat/completions",
        axum_post(move || {
            let fail_hits_c = fail_hits_c.clone();
            async move {
                fail_hits_c.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }),
    );
    let fail_addr = spawn_axum(fail_llm).await;
    let root_fail = id(104);
    let fail_relay = FakeRelay {
        events: vec![json!({
            "id": root_fail,
            "pubkey": owner.public_key().to_hex(),
            "replyTo": Value::Null,
            "createdAt": "2026-10-10T00:00:00.000Z",
            "content": "Thread whose title request fails.",
            "tags": []
        })],
        ..Default::default()
    };
    let fail_state = custom_state(&fail_dir, &owner, fail_relay, |c| {
        c.titles_enabled = true;
        c.openai_compat_base_url = format!("http://{fail_addr}");
        c.title_model = "explicit-model".into();
    });
    let fp = titles_path(&fail_state);
    std::fs::create_dir_all(fp.parent().expect("parent")).expect("mkdir");
    std::fs::write(&fp, "{corrupt").expect("corrupt titles");
    TitleService::spawn(fail_state.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut fail_payload = TriagePayload {
        revision: 1,
        generated_at: iso_ms(now),
        needs_you: 1,
        counts: TriageCounts::default(),
        threads: vec![sample_thread(root_fail.clone(), TriageStatus::NeedsYou, iso_ms(now))],
        channels: vec![],
        seeds: vec![],
    };
    fail_state.titles.apply(&mut fail_payload, now);
    for _ in 0..30 {
        if fail_hits.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fail_hits.load(Ordering::SeqCst), 1);

    // Spawning with titles disabled is a clean no-op.
    let off_state = custom_state(&dir, &owner, FakeRelay::default(), |c| {
        c.titles_enabled = false;
    });
    TitleService::spawn(off_state);
}

// ---------------------------------------------------------------------------
// Recurring jobs inventory & controls (src/jobs.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jobs_inventory_validates_all_scheduler_rules_and_enforces_view_only() {
    // Rejects >64 jobs.
    let too_many: Vec<Value> = (0..65)
        .map(|i| {
            json!({
                "id": format!("j{i}"),
                "name": format!("Job {i}"),
                "host": "host-a",
                "kind": "systemd",
                "unit": format!("j{i}.timer"),
                "schedule": "Hourly"
            })
        })
        .collect();
    assert!(parse_inventory(&serde_json::to_vec(&too_many).expect("json")).is_err());

    // Valid cctv, launchd (view-only + controllable with bridge), and systemd observation-only trigger.
    let valid = json!([
        {
            "id": "cctv-stills",
            "name": "CCTV stills",
            "host": "host-a",
            "kind": "cctv",
            "unit": "stills",
            "path": "/var/lib/cctv",
            "schedule": "Every 5m"
        },
        {
            "id": "mac-ro",
            "name": "Mac observer",
            "host": "host-b",
            "kind": "launchd",
            "unit": "example.test.agent",
            "schedule": "Daily",
            "controllable": false
        },
        {
            "id": "mac-rw",
            "name": "Mac controllable",
            "host": "host-b",
            "kind": "launchd",
            "unit": "example.test.sync",
            "path": "/var/lib/pause",
            "schedule": "Daily",
            "controllable": true
        },
        {
            "id": "sys-obs",
            "name": "Watcher",
            "host": "host-a",
            "kind": "systemd",
            "unit": "watch.timer",
            "trigger": "watch.path",
            "schedule": "On change",
            "controllable": false
        }
    ]);
    let parsed = parse_inventory(&serde_json::to_vec(&valid).expect("json")).expect("valid inventory");
    assert_eq!(parsed.len(), 4);

    // Invalid variants are rejected.
    let bad_cases = [
        // cctv with relative path
        json!([{"id":"a","name":"A","host":"h","kind":"cctv","unit":"stills","path":"rel/path","schedule":"s"}]),
        // cctv with unknown unit
        json!([{"id":"a","name":"A","host":"h","kind":"cctv","unit":"other","path":"/abs","schedule":"s"}]),
        // controllable launchd without absolute path
        json!([{"id":"a","name":"A","host":"h","kind":"launchd","unit":"com.x","schedule":"s","controllable":true}]),
        // trigger on controllable systemd job
        json!([{"id":"a","name":"A","host":"h","kind":"systemd","unit":"a.timer","trigger":"a.path","schedule":"s","controllable":true}]),
        // trigger not ending in .path
        json!([{"id":"a","name":"A","host":"h","kind":"systemd","unit":"a.timer","trigger":"a.service","schedule":"s","controllable":false}]),
        // empty name
        json!([{"id":"a","name":"","host":"h","kind":"systemd","unit":"a.timer","schedule":"s"}]),
        // unknown field (deny_unknown_fields)
        json!([{"id":"a","name":"A","host":"h","kind":"systemd","unit":"a.timer","schedule":"s","extra":1}]),
    ];
    for case in bad_cases {
        assert!(parse_inventory(&serde_json::to_vec(&case).expect("json")).is_err(), "accepted {case}");
    }

    // from_file enforces absolute path and loads valid inventory.
    assert!(JobsService::from_file(std::path::Path::new("relative/jobs.json")).is_err());
    let dir = tempfile::tempdir().expect("tempdir");
    let inv_path = dir.path().join("jobs.json");
    std::fs::write(&inv_path, serde_json::to_vec(&valid).expect("json")).expect("write");
    let svc = JobsService::from_file(&inv_path).expect("from_file");

    // View-only job refuses set_enabled with 403; unknown job returns 404.
    assert_eq!(svc.set_enabled("mac-ro", false).await.unwrap_err().0, 403);
    assert_eq!(svc.set_enabled("missing", true).await.unwrap_err().0, 404);

    // Default snapshot caches within 30s.
    let empty_svc = JobsService::default();
    let s1 = empty_svc.snapshot().await;
    let s2 = empty_svc.snapshot().await;
    assert_eq!(s1["collectedAt"], s2["collectedAt"]);
}

// ---------------------------------------------------------------------------
// Setup claim router, HttpRelayAdmin, env parsing, and code checks (src/setup.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn setup_http_relay_admin_router_claim_and_code_checks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = SetupPaths::new(dir.path());
    let install_pub = init_install_key(&paths).await.expect("init key");
    assert_eq!(install_pubkey(&paths).await.as_deref(), Some(install_pub.as_str()));
    // Calling init_install_key again keeps the same key.
    assert_eq!(init_install_key(&paths).await.expect("idempotent"), install_pub);

    // relay_admin_from_env checks required vars and derives scheme/internal URL.
    assert!(relay_admin_from_env(&paths, &|_| None).await.is_err());
    assert!(relay_admin_from_env(&paths, &|k| (k == "HIVE_RELAY_URL").then(|| "wss://relay.example.test".into()))
        .await
        .is_err());
    let admin_cfg = relay_admin_from_env(&paths, &|k| match k {
        "HIVE_RELAY_URL" => Some("wss://relay.example.test".into()),
        "HIVE_RELAY_HOST" => Some("relay.example.test".into()),
        _ => None,
    })
    .await
    .expect("admin from env");
    assert_eq!(admin_cfg.public_scheme, "https");
    assert_eq!(admin_cfg.internal_url, "https://relay.example.test");

    // Mock relay accepting kind 9030 ("already a member") and kind 9032 (accepted: true).
    let published = Arc::new(Mutex::new(Vec::<(u64, String, bool)>::new()));
    let pub_clone = published.clone();
    let reject_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rej_clone = reject_flag.clone();
    let relay_mock = Router::new().route(
        "/events",
        axum_post(move |headers: HeaderMap, body: axum::body::Bytes| {
            let pub_clone = pub_clone.clone();
            let rej_clone = rej_clone.clone();
            async move {
                let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let has_nostr =
                    headers.get("authorization").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("Nostr "));
                let event: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let kind = event["kind"].as_u64().unwrap_or(0);
                pub_clone.lock().expect("pub").push((kind, host, has_nostr));
                if rej_clone.load(Ordering::SeqCst) {
                    return (StatusCode::BAD_REQUEST, axum::Json(json!({ "accepted": false, "message": "denied" })));
                }
                if kind == 9030 {
                    (StatusCode::OK, axum::Json(json!({ "accepted": false, "message": "already a member" })))
                } else {
                    (StatusCode::OK, axum::Json(json!({ "accepted": true, "message": "" })))
                }
            }
        }),
    );
    let relay_addr = spawn_axum(relay_mock).await;

    let http_admin = Arc::new(HttpRelayAdmin {
        internal_url: format!("http://{relay_addr}"),
        public_host: "relay.example.test".into(),
        public_scheme: "http".into(),
        keys: Keys::generate(),
        client: reqwest::Client::new(),
    });

    // Rejection from relay surfaces as Err.
    reject_flag.store(true, Ordering::SeqCst);
    assert!(http_admin.grant_admin(&id(1)).await.is_err());
    reject_flag.store(false, Ordering::SeqCst);

    // Setup router: /api/version, /api/setup/status, and /api/setup/claim.
    let claimed_notify = Arc::new(Notify::new());
    let setup_app = setup_router(SetupState {
        paths: paths.clone(),
        public_origins: vec![ORIGIN.into()],
        relay: http_admin,
        claimed: claimed_notify.clone(),
    });

    let ver = get(&setup_app, "/api/version", &[]).await;
    assert_eq!(ver.status, StatusCode::OK);
    let status_before = get(&setup_app, "/api/setup/status", &[]).await;
    assert_eq!(status_before.status, StatusCode::OK);
    assert_eq!(status_before.headers.get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    assert_eq!(status_before.json()["claimed"], false);

    // Claim without auth fails with 403.
    let no_auth = post(&setup_app, "/api/setup/claim", &[], &json!({"code": "ABCD-1234"})).await;
    assert_eq!(no_auth.status, StatusCode::FORBIDDEN);

    // Issue claim code and claim over HTTP with NIP-98.
    let code = issue_claim_code(&paths, 10, hive_api::jstime::now_ms()).await.expect("issue code");
    let owner = Keys::generate();
    let claim_body = json!({ "code": code.to_lowercase() }).to_string();
    let claim_auth = nostr_header(&owner, "/api/setup/claim", "POST", Some(claim_body.as_bytes()));
    let claimed_res = send(
        &setup_app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/setup/claim")
            .header("authorization", claim_auth)
            .body(Body::from(claim_body))
            .expect("claim req"),
    )
    .await;
    assert_eq!(claimed_res.status, StatusCode::OK, "{}", claimed_res.error());
    assert_eq!(claimed_res.json()["owner"], owner.public_key().to_hex());
    assert_eq!(read_owner(&paths).await.expect("owner").as_deref(), Some(owner.public_key().to_hex().as_str()));

    let status_after = get(&setup_app, "/api/setup/status", &[]).await;
    assert_eq!(status_after.json()["claimed"], true);
    {
        let evs = published.lock().expect("published");
        assert!(evs.iter().any(|(k, host, auth)| *k == 9030 && host == "relay.example.test" && *auth));
        assert!(evs.iter().any(|(k, host, auth)| *k == 9032 && host == "relay.example.test" && *auth));
    }

    // check_code edge cases: missing, used, wrong pending key, expired (fresh vs resume), wrong code.
    let norm = normalize_code("ab-cd 12-34");
    assert_eq!(norm, "ABCD1234");
    assert!(check_code(None, "ABCD1234", "pk1", 100).is_err());
    let rec = ClaimRecord {
        code_sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(norm.as_bytes())),
        expires_at_ms: 500,
        used_at: None,
        pending_pubkey: None,
    };
    assert!(check_code(Some(&rec), "WRONG", "pk1", 100).is_err());
    assert!(check_code(Some(&rec), "abcd-1234", "pk1", 600).is_err());
    let resuming = ClaimRecord { pending_pubkey: Some("pk1".into()), ..rec.clone() };
    assert!(check_code(Some(&resuming), "abcd-1234", "pk1", 600).is_ok());
    assert!(check_code(Some(&resuming), "abcd-1234", "pk2", 100).is_err());
    let used = ClaimRecord { used_at: Some("2026-10-01T00:00:00.000Z".into()), ..rec };
    assert!(check_code(Some(&used), "abcd-1234", "pk1", 100).is_err());
}

// ---------------------------------------------------------------------------
// Working snapshot & error redaction (src/working.rs + src/error.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn working_entries_filter_invalid_or_expired_and_errors_redact_secrets() {
    let now = 1_791_000_000_000i64;
    let valid_row = json!({
        "channelId": CH_DEV,
        "rootId": id(1),
        "pubkey": id(2),
        "expiresAt": iso_ms(now + 60_000)
    });
    let expired_row = json!({
        "channelId": CH_DEV,
        "rootId": id(3),
        "pubkey": id(4),
        "expiresAt": iso_ms(now - 1)
    });
    let bad_uuid_row = json!({
        "channelId": "not-a-uuid",
        "rootId": id(5),
        "pubkey": id(6),
        "expiresAt": iso_ms(now + 60_000)
    });
    let bad_hex_row = json!({
        "channelId": CH_DEV,
        "rootId": "short",
        "pubkey": id(6),
        "expiresAt": iso_ms(now + 60_000)
    });

    let rows = vec![
        valid_row.to_string(),
        expired_row.to_string(),
        bad_uuid_row.to_string(),
        bad_hex_row.to_string(),
        "{not-json".to_string(),
    ];
    let filtered = entries_from_rows(&rows, now);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].root_id, id(1));

    let relay = FakeRelay { working: vec![valid_row, expired_row], ..Default::default() };
    let snap = working_snapshot(&relay, now).await.expect("snapshot");
    assert_eq!(snap.entries.len(), 1);
    assert_eq!(snap.generated_at, iso_ms(now));

    // Secret redaction & ApiError response formatting.
    let raw = "failed OPENROUTER_API_KEY=tok123 BUZZ_PRIVATE_KEY=nsec1abc sk-or-v1-secret999 ok";
    let redacted = redact_secret_values(raw);
    assert!(!redacted.contains("tok123"));
    assert!(!redacted.contains("nsec1abc"));
    assert!(!redacted.contains("secret999"));
    assert!(redacted.contains("OPENROUTER_API_KEY=…"));
    assert!(redacted.contains("sk-or-v1-…"));

    let resp = ApiError::new(9999, raw).into_response();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    let v: Value = serde_json::from_slice(&body).expect("json");
    assert!(!v["error"].as_str().unwrap_or("").contains("secret999"));

    // Error From conversions & Display.
    assert_eq!(Error::from("msg").to_string(), "msg");
    assert_eq!(Error::from(String::from("owned")).to_string(), "owned");
    assert!(Error::from(std::io::Error::other("io-fail")).to_string().contains("io-fail"));
    assert!(!Error::from(serde_json::from_str::<Value>("{").unwrap_err()).to_string().is_empty());
}
