//! First-owner setup for a self-hosted installation.
//!
//! A fresh server has no owner. `hive-api setup init` creates the
//! installation key, a server-held Nostr key that the relay treats as its
//! configured owner (`RELAY_OWNER_PUBKEY`). `hive-api setup claim-code`
//! writes a one-use, expiring claim code; only its sha256 is stored.
//!
//! Until someone claims the server, `hive-api` serves only `/api/version`,
//! `/api/setup/status` and `/api/setup/claim`. `/api/setup/status` stays open
//! after the claim too: it is the app's handshake (server identity, owner,
//! version, capabilities). A claim is a NIP-98 request
//! (`Authorization: Nostr …`) whose body is `{"code": "…"}`; the payload tag
//! binds the signature to the code. On success the installation key adds the
//! claimer to the relay (kind 9030) and makes them an admin (kind 9032), the
//! claimer's pubkey is written to `owner.json`, the code is spent, and the
//! process exits so its supervisor restarts it in normal mode.
//!
//! Before anything is published, the claimer is written into `claim.json` as
//! the pending claimer. From then on only that key can use the code (even
//! after it expires, or after a new code is made), so a claim whose relay
//! reply was lost, or whose process died mid-way, is finished by retrying
//! with the same key and can never leave a second admin behind.
//!
//! The relay itself only takes an owner from configuration (9032 cannot grant
//! `owner`), which is why the claimer becomes an admin and the installation
//! key stays the relay's owner. Whoever controls the server's disk controls
//! the installation key; that is also the server-admin recovery path.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::auth::nip98::{decode_nostr_header, verify_request_event, RequestFacts};
use crate::auth::store::{random_bytes, safe_equal_hex, sha256_bytes_hex, sha256_hex};
use crate::error::{Error, Res};
use crate::hex_id::assert_hex64;
use crate::jstime::{iso_ms, now_ms};
use crate::state_file::{lock_for, read_json, write_json_atomic};

/// Default claim-code lifetime.
pub const CLAIM_MINUTES: i64 = 60;
/// Code alphabet: no 0/O/1/I/L, so it can be typed from a screen.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
/// 26 symbols of a 31-letter alphabet: about 128 bits.
const CODE_LEN: usize = 26;
/// Path the claim is signed for.
pub const CLAIM_PATH: &str = "/api/setup/claim";

/// Where setup keeps its files (all under the state base directory).
#[derive(Debug, Clone)]
pub struct SetupPaths {
    base: PathBuf,
}

impl SetupPaths {
    /// Files under `state_base`.
    pub fn new(state_base: &Path) -> Self {
        Self { base: state_base.to_path_buf() }
    }
    /// `owner.json`: `{pubkey, claimedAt}` once claimed.
    pub fn owner(&self) -> PathBuf {
        self.base.join("owner.json")
    }
    /// `setup/install-key.json`: the installation key (secret).
    pub fn install_key(&self) -> PathBuf {
        self.base.join("setup").join("install-key.json")
    }
    /// `setup/claim.json`: the current claim code's hash and expiry.
    pub fn claim(&self) -> PathBuf {
        self.base.join("setup").join("claim.json")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallKeyFile {
    secret_key: String,
    pubkey: String,
    created_at: String,
}

/// The stored claim: never the code itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimRecord {
    /// sha256 (hex) of the code.
    pub code_sha256: String,
    /// Expiry, unix ms.
    pub expires_at_ms: i64,
    /// Set once the code has been used.
    #[serde(default)]
    pub used_at: Option<String>,
    /// The key a claim was started for, written before any relay grant.
    /// Only this key may finish the claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_pubkey: Option<String>,
}

/// `owner.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRecord {
    /// Owner pubkey (hex).
    pub pubkey: String,
    /// When the server was claimed (ISO).
    pub claimed_at: String,
}

/// The claimed owner, if any.
pub async fn read_owner(paths: &SetupPaths) -> Res<Option<String>> {
    match read_json(&paths.owner()).await? {
        Some(raw) => {
            let record: OwnerRecord = serde_json::from_value(raw)?;
            Ok(Some(assert_hex64(&record.pubkey, "owner pubkey")?))
        }
        None => Ok(None),
    }
}

/// Create the installation key if there is none; return its pubkey.
pub async fn init_install_key(paths: &SetupPaths) -> Res<String> {
    let path = paths.install_key();
    if let Some(raw) = read_json(&path).await? {
        let file: InstallKeyFile = serde_json::from_value(raw)?;
        return Ok(file.pubkey);
    }
    let keys = nostr::Keys::generate();
    let file = InstallKeyFile {
        secret_key: keys.secret_key().to_secret_hex(),
        pubkey: keys.public_key().to_hex(),
        created_at: iso_ms(now_ms()),
    };
    write_json_atomic(&path, &file).await?;
    Ok(file.pubkey)
}

async fn install_keys(paths: &SetupPaths) -> Res<nostr::Keys> {
    let raw = read_json(&paths.install_key())
        .await?
        .ok_or_else(|| Error::new("no installation key: run `hive-api setup init`"))?;
    let file: InstallKeyFile = serde_json::from_value(raw)?;
    nostr::Keys::parse(&file.secret_key).map_err(|_| Error::new("installation key is unreadable"))
}

/// A new random claim code.
pub fn new_code() -> String {
    let bytes = random_bytes::<CODE_LEN>();
    bytes.iter().map(|b| CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()] as char).collect()
}

/// Normalise what a person typed: upper case, no spaces or dashes.
pub fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_ascii_uppercase()
}

/// Write a fresh claim code (replacing any earlier one) and return it.
/// Refuses once the server has an owner.
pub async fn issue_claim_code(paths: &SetupPaths, minutes: i64, now: i64) -> Res<String> {
    if read_owner(paths).await?.is_some() {
        return Err(Error::new("this server already has an owner"));
    }
    let code = new_code();
    let path = paths.claim();
    let lock = lock_for(&path);
    let _guard = lock.lock().await;
    // A started claim stays bound to its key: that key may already hold relay
    // privileges, so a new code must not let anyone else in.
    let pending_pubkey = match read_json(&path).await? {
        Some(raw) => serde_json::from_value::<ClaimRecord>(raw)?.pending_pubkey,
        None => None,
    };
    let record = ClaimRecord {
        code_sha256: sha256_hex(&code),
        expires_at_ms: now + minutes * 60_000,
        used_at: None,
        pending_pubkey,
    };
    write_json_atomic(&path, &record).await?;
    Ok(code)
}

/// Check a code against the stored claim for `claimer`.
pub fn check_code(record: Option<&ClaimRecord>, code: &str, claimer: &str, now: i64) -> Res<()> {
    let record = record.ok_or_else(|| Error::new("no claim code has been issued on this server"))?;
    if record.used_at.is_some() {
        return Err(Error::new("this claim code has already been used"));
    }
    let resuming = match record.pending_pubkey.as_deref() {
        Some(pending) if pending != claimer => {
            return Err(Error::new("a claim by another key is in progress; finish it with that key"));
        }
        Some(_) => true,
        None => false,
    };
    // A started claim may be finished after the code's expiry.
    if !resuming && now > record.expires_at_ms {
        return Err(Error::new("this claim code has expired; make a new one on the server"));
    }
    if !safe_equal_hex(&sha256_hex(&normalize_code(code)), &record.code_sha256) {
        return Err(Error::new("wrong claim code"));
    }
    Ok(())
}

/// Grants relay membership. A trait so tests need no relay.
#[async_trait::async_trait]
pub trait RelayAdmin: Send + Sync {
    /// Make `pubkey` a relay member, then an admin.
    async fn grant_admin(&self, pubkey: &str) -> Res<()>;
}

/// Publishes kinds 9030 and 9032, signed by the installation key, to the
/// relay's `POST /events` with NIP-98.
pub struct HttpRelayAdmin {
    /// Where to reach the relay (e.g. `http://relay:3000`).
    pub internal_url: String,
    /// The relay's public host: the tenant the relay resolves from `Host`.
    pub public_host: String,
    /// `https` when the relay is public over TLS, else `http`.
    pub public_scheme: String,
    /// The installation key.
    pub keys: nostr::Keys,
    /// HTTP client.
    pub client: reqwest::Client,
}

impl HttpRelayAdmin {
    async fn publish(&self, kind: u16, tags: &[[&str; 2]]) -> Res<()> {
        use nostr::{EventBuilder, Kind, Tag};
        let tags = tags.iter().map(|t| Tag::parse(t.to_vec())).collect::<Result<Vec<_>, _>>();
        let tags = tags.map_err(|e| Error::new(e.to_string()))?;
        let event = EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags)
            .sign_with_keys(&self.keys)
            .map_err(|e| Error::new(e.to_string()))?;
        let body = serde_json::to_vec(&event)?;
        let url = format!("{}://{}/events", self.public_scheme, self.public_host);
        let auth = EventBuilder::new(Kind::Custom(27235), "")
            .tags(vec![
                Tag::parse(["u", url.as_str()]).map_err(|e| Error::new(e.to_string()))?,
                Tag::parse(["method", "POST"]).map_err(|e| Error::new(e.to_string()))?,
                Tag::parse(["payload", sha256_bytes_hex(&body).as_str()]).map_err(|e| Error::new(e.to_string()))?,
            ])
            .sign_with_keys(&self.keys)
            .map_err(|e| Error::new(e.to_string()))?;
        let header = format!("Nostr {}", STANDARD.encode(serde_json::to_vec(&auth)?));
        let response = self
            .client
            .post(format!("{}/events", self.internal_url.trim_end_matches('/')))
            .header(reqwest::header::HOST, &self.public_host)
            .header(reqwest::header::AUTHORIZATION, header)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| Error::new(format!("relay unreachable: {e}")))?;
        let status = response.status();
        let reply: Value = response.json().await.unwrap_or(Value::Null);
        let accepted = reply.get("accepted").and_then(Value::as_bool) == Some(true);
        let message = reply.get("message").and_then(Value::as_str).unwrap_or("");
        // A repeat 9030 for an existing member is a relay-side no-op.
        if status.is_success() && (accepted || message.contains("already")) {
            return Ok(());
        }
        Err(Error::new(format!("relay refused kind {kind}: {status} {message}")))
    }
}

#[async_trait::async_trait]
impl RelayAdmin for HttpRelayAdmin {
    async fn grant_admin(&self, pubkey: &str) -> Res<()> {
        self.publish(9030, &[["p", pubkey], ["role", "member"]]).await?;
        self.publish(9032, &[["p", pubkey], ["role", "admin"]]).await
    }
}

/// What the setup server needs.
#[derive(Clone)]
pub struct SetupState {
    /// File locations.
    pub paths: SetupPaths,
    /// Origins the claim may be signed for (`HIVE_PUBLIC_ORIGINS`).
    pub public_origins: Vec<String>,
    /// Relay membership.
    pub relay: Arc<dyn RelayAdmin>,
    /// Fired once the server has been claimed.
    pub claimed: Arc<Notify>,
}

#[derive(Debug, Deserialize)]
struct ClaimBody {
    code: String,
}

/// Verify a claim request and, if it is good, make its signer the owner.
pub async fn claim(state: &SetupState, headers: &HeaderMap, method: &Method, uri: &Uri, body: &[u8]) -> Res<String> {
    let now = now_ms();
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| Error::new("sign the claim with your key (Authorization: Nostr)"))?;
    let raw = decode_nostr_header(header)?;
    let claimer = raw
        .get("pubkey")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new("claim event has no pubkey"))
        .and_then(|pk| assert_hex64(pk, "claimer pubkey"))?;
    let path_and_query = uri.path_and_query().map_or(CLAIM_PATH, |p| p.as_str());
    if path_and_query != CLAIM_PATH {
        return Err(Error::new("claim URL must not carry a query"));
    }
    let facts = RequestFacts { method: method.as_str(), path_and_query, body };
    verify_request_event(&raw, &claimer, &state.public_origins, &facts, now)?;
    let parsed: ClaimBody = serde_json::from_slice(body).map_err(|_| Error::new("body must be {\"code\": \"…\"}"))?;

    let path = state.paths.claim();
    let lock = lock_for(&path);
    let _guard = lock.lock().await;
    if read_owner(&state.paths).await?.is_some() {
        return Err(Error::new("this server already has an owner"));
    }
    let record = match read_json(&path).await? {
        Some(raw) => Some(serde_json::from_value::<ClaimRecord>(raw)?),
        None => None,
    };
    check_code(record.as_ref(), &parsed.code, &claimer, now)?;
    let mut record = record.expect("checked above");
    // Bind the claim to this key on disk before the relay hears of it.
    if record.pending_pubkey.is_none() {
        record.pending_pubkey = Some(claimer.clone());
        write_json_atomic(&path, &record).await?;
    }
    // Repeating a grant for the same key is harmless, so a retry just redoes it.
    state.relay.grant_admin(&claimer).await?;
    let owner = OwnerRecord { pubkey: claimer.clone(), claimed_at: iso_ms(now) };
    write_json_atomic(&state.paths.owner(), &owner).await?;
    record.used_at = Some(iso_ms(now));
    write_json_atomic(&path, &record).await?;
    Ok(claimer)
}

/// Bootstrap features before a claim. Add a name per contract; never reuse one.
pub const UNCLAIMED_CAPABILITIES: &[&str] = &["setup-status-v1", "setup-claim-nip98-v1"];
/// Bootstrap features once the server has an owner.
pub const CLAIMED_CAPABILITIES: &[&str] =
    &["setup-status-v1", "owner-nip98-v1", "device-pairing-v1", "hosted-proxy-v1"];

/// The installation key's pubkey (the server's stable identity), if set up.
pub async fn install_pubkey(paths: &SetupPaths) -> Option<String> {
    match read_json(&paths.install_key()).await {
        Ok(Some(raw)) => raw.get("pubkey").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// Where the owner came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerSource {
    /// Nobody yet.
    None,
    /// First-owner claim (`owner.json`).
    Claim,
    /// Configured (`HIVE_OWNER_PUBKEY`), as on an existing deployment.
    Config,
}

/// Which router is answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeMode {
    /// Setup routes only (before the claim, and briefly after it until the
    /// supervisor restarts hive-api).
    Setup,
    /// The full API.
    Normal,
}

/// Bootstrap features the answering router really serves. Setup mode never
/// advertises the owner routes, even once `owner.json` exists, so a client
/// waiting for `device-pairing-v1` waits for the restart into normal mode.
fn bootstrap_capabilities(mode: ServeMode, claimed: bool) -> &'static [&'static str] {
    match (mode, claimed) {
        (ServeMode::Normal, _) => CLAIMED_CAPABILITIES,
        (ServeMode::Setup, false) => UNCLAIMED_CAPABILITIES,
        (ServeMode::Setup, true) => RESTARTING_CAPABILITIES,
    }
}

/// Setup mode after a successful claim, before the restart.
pub const RESTARTING_CAPABILITIES: &[&str] = &["setup-status-v1"];

/// The `GET /api/setup/status` body, before and after a claim. Public: no
/// secrets, only what a phone needs to recognise the server and decide what
/// it can do. `hosted` is agentd's own capability report.
pub fn status_body(
    mode: ServeMode,
    install: Option<String>,
    owner: Option<&str>,
    source: OwnerSource,
    auth_required: bool,
    hosted: Value,
) -> Value {
    let claimed = owner.is_some();
    json!({
        "mode": match mode { ServeMode::Setup => "setup", ServeMode::Normal => "normal" },
        "claimed": claimed,
        "installPubkey": install,
        "owner": owner,
        "ownerSource": match source {
            OwnerSource::None => Value::Null,
            OwnerSource::Claim => json!("claim"),
            OwnerSource::Config => json!("config"),
        },
        "authRequired": auth_required,
        "version": crate::version::current(),
        "release": std::env::var("HIVE_SERVER_RELEASE").ok().map(|r| r.trim().to_string()).filter(|r| !r.is_empty()),
        "capabilities": {
            "bootstrap": bootstrap_capabilities(mode, claimed),
            "hosted": hosted,
        },
    })
}

async fn get_status(State(state): State<SetupState>) -> Response {
    let install = install_pubkey(&state.paths).await;
    // Setup mode normally has no owner; if one was just written, say so, but
    // hosted agents only appear after the restart into normal mode.
    let owner = read_owner(&state.paths).await.ok().flatten();
    let source = if owner.is_some() { OwnerSource::Claim } else { OwnerSource::None };
    let hosted = json!({ "available": false });
    let body = status_body(ServeMode::Setup, install, owner.as_deref(), source, owner.is_some(), hosted);
    (StatusCode::OK, [(axum::http::header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn post_claim(
    State(state): State<SetupState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    match claim(&state, &headers, &method, &uri, &body).await {
        Ok(owner) => {
            tracing::info!(%owner, "server claimed");
            state.claimed.notify_one();
            (StatusCode::OK, Json(json!({ "ok": true, "owner": owner }))).into_response()
        }
        Err(error) => {
            tracing::warn!(error = %error.0, "claim refused");
            (StatusCode::FORBIDDEN, Json(json!({ "error": error.0 }))).into_response()
        }
    }
}

/// The router served while the server has no owner.
pub fn setup_router(state: SetupState) -> Router {
    Router::new()
        .route("/api/version", get(|| async { Json(crate::version::current()) }))
        .route("/api/setup/status", get(get_status))
        .route(CLAIM_PATH, post(post_claim))
        .with_state(state)
}

/// Build the relay client from the environment for the setup server.
pub async fn relay_admin_from_env(paths: &SetupPaths, lookup: &dyn Fn(&str) -> Option<String>) -> Res<HttpRelayAdmin> {
    let get = |name: &str| lookup(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let relay_url = get("HIVE_RELAY_URL").ok_or_else(|| Error::new("HIVE_RELAY_URL is required"))?;
    let public_scheme = if relay_url.starts_with("wss://") { "https" } else { "http" }.to_string();
    let public_host = get("HIVE_RELAY_HOST").ok_or_else(|| Error::new("HIVE_RELAY_HOST is required"))?;
    let internal_url = get("HIVE_RELAY_INTERNAL_URL").unwrap_or_else(|| format!("{public_scheme}://{public_host}"));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::new(e.to_string()))?;
    Ok(HttpRelayAdmin { internal_url, public_host, public_scheme, keys: install_keys(paths).await?, client })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use std::sync::Mutex;

    /// Records grants. With `lose_replies` set, the grant still lands (as on
    /// the relay) but the caller sees an error, like a lost response.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>, std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl RelayAdmin for Recorder {
        async fn grant_admin(&self, pubkey: &str) -> Res<()> {
            self.0.lock().unwrap().push(pubkey.to_string());
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::new("relay unreachable: reply lost"));
            }
            Ok(())
        }
    }

    const ORIGIN: &str = "https://hive.example";

    fn state(dir: &Path) -> (SetupState, Arc<Recorder>) {
        let recorder = Arc::new(Recorder::default());
        let state = SetupState {
            paths: SetupPaths::new(dir),
            public_origins: vec![ORIGIN.into()],
            relay: recorder.clone(),
            claimed: Arc::new(Notify::new()),
        };
        (state, recorder)
    }

    fn request(keys: &Keys, url: &str, body: &[u8]) -> HeaderMap {
        let event = EventBuilder::new(Kind::Custom(27235), "")
            .tags(vec![
                Tag::parse(["u", url]).unwrap(),
                Tag::parse(["method", "POST"]).unwrap(),
                Tag::parse(["payload", sha256_bytes_hex(body).as_str()]).unwrap(),
            ])
            .sign_with_keys(keys)
            .unwrap();
        let mut headers = HeaderMap::new();
        let value = format!("Nostr {}", STANDARD.encode(serde_json::to_vec(&event).unwrap()));
        headers.insert(axum::http::header::AUTHORIZATION, value.parse().unwrap());
        headers
    }

    async fn try_claim(state: &SetupState, keys: &Keys, code: &str) -> Res<String> {
        let body = serde_json::to_vec(&json!({ "code": code })).unwrap();
        let headers = request(keys, &format!("{ORIGIN}{CLAIM_PATH}"), &body);
        let uri: Uri = CLAIM_PATH.parse().unwrap();
        claim(state, &headers, &Method::POST, &uri, &body).await
    }

    #[test]
    fn setup_mode_after_the_claim_does_not_advertise_owner_routes() {
        let owner = "cd".repeat(32);
        let body = status_body(
            ServeMode::Setup,
            Some("ab".repeat(32)),
            Some(&owner),
            OwnerSource::Claim,
            true,
            json!({ "available": false }),
        );
        assert_eq!(body["claimed"], json!(true));
        assert_eq!(body["mode"], json!("setup"));
        assert_eq!(body["capabilities"]["bootstrap"], json!(RESTARTING_CAPABILITIES));
        let normal =
            status_body(ServeMode::Normal, Some("ab".repeat(32)), Some(&owner), OwnerSource::Claim, true, json!({}));
        assert_eq!(normal["mode"], json!("normal"));
        assert_eq!(normal["capabilities"]["bootstrap"], json!(CLAIMED_CAPABILITIES));
    }

    #[test]
    fn unclaimed_status_offers_only_the_claim() {
        let body = status_body(
            ServeMode::Setup,
            Some("ab".repeat(32)),
            None,
            OwnerSource::None,
            false,
            json!({ "available": false }),
        );
        assert_eq!(body["mode"], json!("setup"));
        assert_eq!(body["claimed"], json!(false));
        assert_eq!(body["owner"], Value::Null);
        assert_eq!(body["ownerSource"], Value::Null);
        assert_eq!(body["installPubkey"], json!("ab".repeat(32)));
        assert_eq!(body["capabilities"]["bootstrap"], json!(UNCLAIMED_CAPABILITIES));
        assert_eq!(body["capabilities"]["hosted"]["available"], json!(false));
    }

    #[tokio::test]
    async fn a_good_claim_makes_the_signer_owner_once() {
        let dir = tempfile::tempdir().unwrap();
        let (state, recorder) = state(dir.path());
        let code = issue_claim_code(&state.paths, CLAIM_MINUTES, now_ms()).await.unwrap();
        let alice = Keys::generate();
        let typed = format!(" {}-{} ", code[..13].to_lowercase(), &code[13..]);
        let owner = try_claim(&state, &alice, &typed).await.unwrap();
        assert_eq!(owner, alice.public_key().to_hex());
        assert_eq!(read_owner(&state.paths).await.unwrap(), Some(owner.clone()));
        assert_eq!(*recorder.0.lock().unwrap(), vec![owner]);
        let again = try_claim(&state, &Keys::generate(), &code).await.unwrap_err();
        assert!(again.0.contains("already has an owner"), "{again}");
        assert!(issue_claim_code(&state.paths, CLAIM_MINUTES, now_ms()).await.is_err());
    }

    #[tokio::test]
    async fn wrong_expired_or_missing_codes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (state, recorder) = state(dir.path());
        let alice = Keys::generate();
        assert!(try_claim(&state, &alice, "ABC").await.unwrap_err().0.contains("no claim code"));
        let code = issue_claim_code(&state.paths, CLAIM_MINUTES, now_ms()).await.unwrap();
        assert!(try_claim(&state, &alice, &new_code()).await.unwrap_err().0.contains("wrong claim code"));
        // A new code replaces the old one.
        issue_claim_code(&state.paths, CLAIM_MINUTES, now_ms()).await.unwrap();
        assert!(try_claim(&state, &alice, &code).await.unwrap_err().0.contains("wrong claim code"));
        let expired = issue_claim_code(&state.paths, -1, now_ms()).await.unwrap();
        assert!(try_claim(&state, &alice, &expired).await.unwrap_err().0.contains("expired"));
        assert!(recorder.0.lock().unwrap().is_empty());
        assert_eq!(read_owner(&state.paths).await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_signature_must_cover_this_url_and_this_body() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = state(dir.path());
        let code = issue_claim_code(&state.paths, CLAIM_MINUTES, now_ms()).await.unwrap();
        let alice = Keys::generate();
        let uri: Uri = CLAIM_PATH.parse().unwrap();
        let body = serde_json::to_vec(&json!({ "code": code })).unwrap();
        // Signed for another server.
        let headers = request(&alice, &format!("https://evil.example{CLAIM_PATH}"), &body);
        assert!(claim(&state, &headers, &Method::POST, &uri, &body).await.is_err());
        // Signed over a different body (someone swapping in their code).
        let other = serde_json::to_vec(&json!({ "code": "X" })).unwrap();
        let headers = request(&alice, &format!("{ORIGIN}{CLAIM_PATH}"), &other);
        assert!(claim(&state, &headers, &Method::POST, &uri, &body).await.is_err());
        // Unsigned.
        assert!(claim(&state, &HeaderMap::new(), &Method::POST, &uri, &body).await.is_err());
        assert_eq!(read_owner(&state.paths).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_lost_grant_reply_binds_the_claim_to_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let (setup, recorder) = state(dir.path());
        let code = issue_claim_code(&setup.paths, CLAIM_MINUTES, now_ms()).await.unwrap();
        let (alice, bob) = (Keys::generate(), Keys::generate());
        recorder.1.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(try_claim(&setup, &alice, &code).await.is_err());
        recorder.1.store(false, std::sync::atomic::Ordering::SeqCst);
        // Sol's reproduction: the same code for a different key must fail.
        let refused = try_claim(&setup, &bob, &code).await.unwrap_err();
        assert!(refused.0.contains("another key"), "{refused}");
        // So must a fresh code made on the server, and an expired one.
        let fresh = issue_claim_code(&setup.paths, CLAIM_MINUTES, now_ms()).await.unwrap();
        assert!(try_claim(&setup, &bob, &fresh).await.unwrap_err().0.contains("another key"));
        let expired = issue_claim_code(&setup.paths, -1, now_ms()).await.unwrap();
        assert!(try_claim(&setup, &bob, &expired).await.unwrap_err().0.contains("another key"));
        // After a restart (new state, same disk) the first key finishes it,
        // even with the code expired.
        let (restarted, recorder2) = state(dir.path());
        let owner = try_claim(&restarted, &alice, &expired).await.unwrap();
        assert_eq!(owner, alice.public_key().to_hex());
        assert_eq!(read_owner(&restarted.paths).await.unwrap(), Some(owner.clone()));
        let granted: Vec<String> =
            recorder.0.lock().unwrap().iter().chain(recorder2.0.lock().unwrap().iter()).cloned().collect();
        assert!(granted.iter().all(|k| *k == owner), "only the first key was ever granted: {granted:?}");
    }

    #[test]
    fn codes_are_long_and_typeable() {
        let code = new_code();
        assert_eq!(code.len(), CODE_LEN);
        assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)));
        assert_ne!(code, new_code());
    }
}
