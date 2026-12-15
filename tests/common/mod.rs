//! Shared helpers for the router and golden tests.
#![allow(dead_code)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use axum::Router;
use futures_util::future::BoxFuture;
use hive_api::config::Config;
use hive_api::db::{MemberRow, RelayData, TriageRows};
use hive_api::error::Res;
use hive_api::routes::router;
use hive_api::state::AppState;
use http_body_util::BodyExt;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

pub const ORIGIN: &str = "https://hive.example.test";
pub const CH_DEV: &str = "11111111-1111-4111-8111-111111111111";
pub const CH_INFRA: &str = "22222222-2222-4222-8222-222222222222";
pub const CH_EMPTY: &str = "33333333-3333-4333-8333-333333333333";

pub fn id(n: u64) -> String {
    format!("{n:064x}")
}

/// Canned relay rows (the JSON the SQL returns).
#[derive(Clone, Default)]
pub struct FakeRelay {
    pub working: Vec<Value>,
    pub facts: Vec<Value>,
    pub empty: Vec<Value>,
    pub profiles: Vec<(String, String)>,
    pub versions: Vec<Value>,
    pub events: Vec<Value>,
    pub members: Vec<MemberRow>,
    /// `(root, sha256)` pairs whose thread references the blob.
    pub blob_refs: Vec<(String, String)>,
    /// The canvas row, when the channel exists.
    pub canvas: Option<Value>,
    /// Reaction rows (the relay applies the limit; the fake returns them all).
    pub reactions: Vec<Value>,
    /// Relay member rows.
    pub relay_members: Vec<Value>,
    /// `(participant set, {channelId, hidden} row)` DMs, found by participant hash.
    pub dms: Vec<(Vec<String>, Value)>,
    /// Owner routine rows (scheduled workflows).
    pub routines: Vec<Value>,
    /// Title-access rows (`rootId`, `channelId`, `channelType`, `visibility`,
    /// `member`, `relayMember`). The route applies the read rule itself.
    pub title_channels: Vec<Value>,
    /// Search hit rows returned by `search_rows`.
    pub search: Vec<Value>,
    /// Lookup rows by routine id (see `sql::ROUTINE_LOOKUP`).
    pub routine_lookups: Vec<(String, Value)>,
}

impl RelayData for FakeRelay {
    fn change_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn working_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.working.iter().map(Value::to_string).collect()) })
    }

    fn triage_rows(&self) -> BoxFuture<'_, Res<TriageRows>> {
        Box::pin(async move {
            Ok(TriageRows {
                facts: self.facts.iter().map(Value::to_string).collect(),
                empty_channels: self.empty.iter().map(Value::to_string).collect(),
            })
        })
    }
    fn profile_rows(&self) -> BoxFuture<'_, Res<Vec<(String, String)>>> {
        Box::pin(async move { Ok(self.profiles.clone()) })
    }
    fn search_rows<'a>(&'a self, _query: &'a str, _root: Option<&'a str>) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.search.iter().map(Value::to_string).collect()) })
    }
    fn thread_version_rows<'a>(&'a self, _roots: &'a [String]) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.versions.iter().map(Value::to_string).collect()) })
    }
    fn thread_event_rows<'a>(&'a self, _root: &'a str) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.events.iter().map(Value::to_string).collect()) })
    }
    fn member_rows<'a>(&'a self, _channel: &'a str) -> BoxFuture<'a, Res<Vec<MemberRow>>> {
        Box::pin(async move { Ok(self.members.clone()) })
    }
    fn thread_references_blob<'a>(&'a self, root: &'a str, sha256: &'a str) -> BoxFuture<'a, Res<bool>> {
        Box::pin(async move { Ok(self.blob_refs.iter().any(|(r, s)| r == root && s == sha256)) })
    }
    fn thread_references_drive_file<'a>(&'a self, root: &'a str, id: &'a str) -> BoxFuture<'a, Res<bool>> {
        self.thread_references_blob(root, id)
    }
    fn canvas_row<'a>(&'a self, _channel: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async move { Ok(self.canvas.as_ref().map(Value::to_string)) })
    }
    fn reaction_rows<'a>(&'a self, _root: &'a str, limit: i64) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.reactions.iter().take(limit as usize).map(Value::to_string).collect()) })
    }
    fn relay_member_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.relay_members.iter().map(Value::to_string).collect()) })
    }
    fn routine_rows(&self) -> BoxFuture<'_, Res<Vec<String>>> {
        Box::pin(async move { Ok(self.routines.iter().map(Value::to_string).collect()) })
    }
    fn title_access_rows<'a>(&'a self, _caller: &'a str, roots: &'a [String]) -> BoxFuture<'a, Res<Vec<String>>> {
        Box::pin(async move {
            Ok(self
                .title_channels
                .iter()
                .filter(|row| {
                    row.get("rootId")
                        .and_then(Value::as_str)
                        .is_some_and(|root| roots.iter().any(|wanted| wanted == root))
                })
                .map(Value::to_string)
                .collect())
        })
    }
    fn routine_lookup_row<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async move { Ok(self.routine_lookups.iter().find(|(k, _)| k == id).map(|(_, v)| v.to_string())) })
    }
    fn dm_row<'a>(&'a self, hash: &'a str) -> BoxFuture<'a, Res<Option<String>>> {
        Box::pin(async move {
            let matches =
                |set: &Vec<String>| hive_api::db::load::dm_participant_hash(set).ok().as_deref() == Some(hash);
            Ok(self.dms.iter().find(|(set, _)| matches(set)).map(|(_, row)| row.to_string()))
        })
    }
}

/// Records every systemd call; `show` answers from `states` (unit → output),
/// else a not-found unit.
#[derive(Default)]
pub struct FakeUnits {
    pub states: std::collections::HashMap<String, String>,
    pub calls: std::sync::Mutex<Vec<String>>,
}

impl FakeUnits {
    pub fn with(states: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            states: states.iter().map(|(u, s)| ((*u).to_string(), (*s).to_string())).collect(),
            calls: Default::default(),
        })
    }
    pub fn restarts(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .filter_map(|c| c.strip_prefix("restart ").map(str::to_string))
            .collect()
    }
}

impl hive_api::units::UnitControl for FakeUnits {
    fn show<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            self.calls.lock().expect("calls").push(format!("show {unit}"));
            Ok(self.states.get(unit).cloned().unwrap_or_else(|| {
                "LoadState=not-found\nUnitFileState=\nActiveState=inactive\nSubState=dead\nMainPID=0\n".to_string()
            }))
        })
    }
    fn restart<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls.lock().expect("calls").push(format!("restart {unit}"));
            Ok(())
        })
    }
}

pub struct Harness {
    pub app: Router,
    pub state: AppState,
    pub owner: Keys,
    pub dir: tempfile::TempDir,
}

pub fn harness(relay: FakeRelay) -> Harness {
    harness_with(|_| relay)
}

/// Build a harness whose relay rows can mention the generated owner key.
pub fn harness_with(make_relay: impl FnOnce(&str) -> FakeRelay) -> Harness {
    harness_full(make_relay, None, None)
}

/// A harness whose systemd calls go to `units`.
#[allow(dead_code)]
pub fn harness_with_units(
    make_relay: impl FnOnce(&str) -> FakeRelay,
    units: Arc<dyn hive_api::units::UnitControl>,
) -> Harness {
    harness_full(make_relay, None, Some(units))
}

/// A harness whose desktop service is `desktop` (otherwise the feature is off).
#[allow(dead_code)]
pub fn harness_with_desktop(desktop: hive_api::desktop::DesktopService) -> Harness {
    harness_full(|_| FakeRelay::default(), Some(desktop), None)
}

/// A harness for a self-hosted server: `HIVE_REQUIRE_AUTH` on.
#[allow(dead_code)]
pub fn harness_requiring_auth() -> Harness {
    harness_config(|_| FakeRelay::default(), None, None, |config| config.require_auth = true)
}

#[allow(dead_code)]
pub fn harness_with_usage_source() -> Harness {
    harness_config(
        |_| FakeRelay::default(),
        None,
        None,
        |config| {
            config.usage_source_url = Some("https://feed.example.test/usage".into());
            config.usage_source_token = Some("fixture-feed-token".into());
        },
    )
}

/// Like [`harness_requiring_auth`], with the caller's relay rows.
pub fn harness_requiring_auth_with(make_relay: impl FnOnce(&str) -> FakeRelay) -> Harness {
    harness_config(make_relay, None, None, |config| config.require_auth = true)
}

fn harness_full(
    make_relay: impl FnOnce(&str) -> FakeRelay,
    desktop: Option<hive_api::desktop::DesktopService>,
    units: Option<Arc<dyn hive_api::units::UnitControl>>,
) -> Harness {
    harness_config(make_relay, desktop, units, |_| {})
}

fn harness_config(
    make_relay: impl FnOnce(&str) -> FakeRelay,
    desktop: Option<hive_api::desktop::DesktopService>,
    units: Option<Arc<dyn hive_api::units::UnitControl>>,
    adjust: impl FnOnce(&mut Config),
) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let owner = Keys::generate();
    let relay = make_relay(&owner.public_key().to_hex());
    let mut config = Config::for_tests(dir.path().join("state"));
    config.owner_pubkey = owner.public_key().to_hex();
    config.public_origins = vec![ORIGIN.to_string()];
    config.agents_dir = dir.path().join("agents");
    config.home = dir.path().join("home");
    adjust(&mut config);
    let mut state = AppState::new(config, Arc::new(relay));
    if let Some(desktop) = desktop {
        state = state.with_desktop(desktop);
    }
    if let Some(units) = units {
        state = state.with_units(units);
    }
    Harness { app: router(state.clone()), state, owner, dir }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub bytes: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
    pub fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or("").to_string()
    }
}

pub async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response: Response<Body> = app.clone().oneshot(request).await.expect("response");
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.expect("body").to_bytes().to_vec();
    Reply { status: parts.status, headers: parts.headers, bytes }
}

pub fn request(method: Method, uri: &str, headers: &[(&str, &str)], body: Option<&Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    match body {
        Some(body) => {
            builder.header("content-type", "application/json").body(Body::from(body.to_string())).expect("request")
        }
        None => builder.body(Body::empty()).expect("request"),
    }
}

pub async fn get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> Reply {
    send(app, request(Method::GET, uri, headers, None)).await
}

pub async fn post(app: &Router, uri: &str, headers: &[(&str, &str)], body: &Value) -> Reply {
    send(app, request(Method::POST, uri, headers, Some(body))).await
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// A signed NIP-98 event as an `Authorization: Nostr …` header value.
pub fn nostr_header(keys: &Keys, path_and_query: &str, method: &str, body: Option<&[u8]>) -> String {
    nostr_header_with(keys, &format!("{ORIGIN}{path_and_query}"), method, body, now_secs())
}

pub fn nostr_header_with(keys: &Keys, url: &str, method: &str, body: Option<&[u8]>, created_at: u64) -> String {
    let mut tags = vec![Tag::parse(["u", url]).expect("u"), Tag::parse(["method", method]).expect("method")];
    if let Some(body) = body {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).expect("payload"));
    }
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(created_at))
        .sign_with_keys(keys)
        .expect("sign");
    let json = serde_json::to_string(&event).expect("json");
    format!("Nostr {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, json))
}

/// Pair a device through the real endpoints; returns its token.
pub async fn pair_device(h: &Harness, scope: &str) -> String {
    pair_device_with(h, scope, json!({})).await
}

/// Pair a device, merging `extra` (e.g. `{"desktopView": true}`) into the approval.
#[allow(dead_code)]
pub async fn pair_device_with(h: &Harness, scope: &str, extra: Value) -> String {
    let csrf = [("x-buzz-triage", "1")];
    let start = post(&h.app, "/api/auth/device", &csrf, &json!({"action": "start", "label": "TV"})).await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.error());
    let user_code = start.json()["userCode"].as_str().unwrap_or("").to_string();
    let device_code = start.json()["deviceCode"].as_str().unwrap_or("").to_string();
    let mut approval = json!({"action": "approve", "userCode": user_code, "scope": scope});
    if let (Some(base), Some(more)) = (approval.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    let body = approval.to_string();
    let auth = nostr_header(&h.owner, "/api/auth/devices", "POST", Some(body.as_bytes()));
    let approve = send(
        &h.app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/auth/devices")
            .header("authorization", auth)
            .body(Body::from(body))
            .expect("request"),
    )
    .await;
    assert_eq!(approve.status, StatusCode::OK, "{}", approve.error());
    let poll = post(&h.app, "/api/auth/device", &csrf, &json!({"action": "poll", "deviceCode": device_code})).await;
    poll.json()["token"].as_str().unwrap_or("").to_string()
}

/// One thread-fact row, as the triage SQL returns it.
pub fn fact_row(root: u64, channel: &str, name: &str, owner: &str, extra: Value) -> Value {
    let mut row = json!({
        "rootId": id(root), "channelId": channel, "channelName": name, "channelType": "stream", "peers": null,
        "rootAt": "2026-10-02T00:00:00+00:00", "rootPubkey": owner, "rootContent": "root text",
        "lastId": id(root + 1000), "lastAt": "2026-10-02T00:10:00+00:00", "lastPubkey": "aa".repeat(32),
        "lastContent": "Merged.\n\nStatus: done", "ownerLastAt": "2026-10-02T00:05:00+00:00",
        "mentionLastId": id(root + 1000), "mentionLastAt": "2026-10-02T00:10:00+00:00",
        "mentionTail": "Merged.\n\nStatus: done", "askId": null, "askAt": null, "askTail": null,
        "assignees": [], "assigneeDoneAt": null, "count": 3
    });
    if let (Some(base), Some(patch)) = (row.as_object_mut(), extra.as_object()) {
        base.extend(patch.clone());
    }
    row
}
