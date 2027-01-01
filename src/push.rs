//! Push notifications to the owner's iPhone and iPad (APNs) and Android
//! phone (FCM).
//!
//! The apps register their device token with `POST /api/push/register`.
//! A background worker watches the triage list: when a thread that needs the
//! owner gets a new latest message from someone else, every registered device
//! gets an alert that opens the thread. The app badge is the Needs-you count;
//! when only the count changes (a settle elsewhere), a badge-only push keeps
//! it right. State lives in `push.json` beside `triage.json`.
//!
//! APNs is off unless `HIVE_APNS_KEY_FILE`, `HIVE_APNS_KEY_ID` and
//! `HIVE_APNS_TEAM_ID` are set; FCM is off unless
//! `HIVE_FCM_SERVICE_ACCOUNT_FILE` is. FCM messages carry no message text
//! (Google relays them): only the channel name and the ids the app needs,
//! which then fetches the thread itself over the tailnet.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Error, Res};
use crate::google::GoogleToken;
use crate::jstime::{iso_ms, now_ms, parse_ms};
use crate::state::AppState;
use crate::state_file::{lock_for, read_json, write_json_atomic};
use crate::triage::model::{ReportKind, TriagePayload, TriageStatus, TriageThread};

/// How often the worker looks for new replies.
const POLL: Duration = Duration::from_secs(5);
/// More new threads than this in one pass become one summary alert.
const SUMMARY_OVER: usize = 3;
/// Forget notified threads untouched for this long.
const FORGET_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Apple accepts a provider token for up to an hour; renew well before.
const TOKEN_LIFE_SECS: i64 = 45 * 60;
/// Longest alert body, in code points.
const BODY_CHARS: usize = 180;
/// OAuth scope for the FCM v1 API.
const FCM_SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";

/// APNs settings from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApnsSettings {
    /// Path to the `.p8` key from the Apple developer account.
    pub key_file: PathBuf,
    /// Its Key ID.
    pub key_id: String,
    /// The developer Team ID.
    pub team_id: String,
    /// The app's bundle id (`apns-topic`).
    pub topic: String,
}

/// FCM settings from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FcmSettings {
    /// Firebase service-account JSON (`project_id`, `client_email`,
    /// `private_key`), from the Firebase project's service accounts.
    pub service_account_file: PathBuf,
}

/// Push server for a device token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PushEnvironment {
    /// APNs, development-signed builds (how the apps are installed today).
    Sandbox,
    /// APNs, App Store / TestFlight builds.
    Production,
    /// Android, through Firebase Cloud Messaging.
    Fcm,
}

impl PushEnvironment {
    fn apns_host(self) -> Option<&'static str> {
        match self {
            Self::Sandbox => Some("https://api.sandbox.push.apple.com"),
            Self::Production => Some("https://api.push.apple.com"),
            Self::Fcm => None,
        }
    }
}

/// One registered device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushDevice {
    /// Sandbox or production.
    pub environment: PushEnvironment,
    /// Name the device gave itself.
    pub device_name: String,
    /// The paired Hive device behind the registration, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hive_device_id: Option<String>,
    /// When it last registered (ISO).
    pub registered_at: String,
}

/// The latest message the owner was alerted about, per thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notified {
    /// Event id.
    pub last_id: String,
    /// When (ISO).
    pub at: String,
}

/// `push.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushFile {
    /// Device token (APNs: lowercase hex; FCM: as issued) → device.
    #[serde(default)]
    pub devices: BTreeMap<String, PushDevice>,
    /// Root id → latest alerted message.
    #[serde(default)]
    pub notified: BTreeMap<String, Notified>,
    /// The badge last sent; `None` until the first pass.
    #[serde(default)]
    pub badge: Option<i64>,
}

/// Custom lock-screen notification sound bundled in the Apple and Android apps.
/// Older app builds without the bundled file fall back to the OS default sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PushSound {
    /// Rising chime for questions, reviews, untagged alerts, or mixed summaries.
    #[default]
    NeedsYou,
    /// Softer chime for routine `Status: done` updates.
    Done,
}

impl PushSound {
    /// Filename inside the Apple app bundle for APNs `aps.sound`.
    pub fn apns_name(self) -> &'static str {
        match self {
            Self::NeedsYou => "hive_needs_you.wav",
            Self::Done => "hive_done.wav",
        }
    }

    /// Logical cue identifier in FCM `data.sound` (selects Android notification channel).
    pub fn fcm_name(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs_you",
            Self::Done => "done",
        }
    }

    fn for_thread(thread: &TriageThread) -> Self {
        if thread.report_kind == Some(ReportKind::Done) {
            Self::Done
        } else {
            Self::NeedsYou
        }
    }
}

/// One alert to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    /// Title line.
    pub title: String,
    /// Body.
    pub body: String,
    /// Thread to open; `None` for a summary.
    pub open: Option<OpenThread>,
    /// Which bundled Hive chime to play on the lock screen.
    pub sound: PushSound,
}

/// The thread an alert opens, and the message it is about (for Settle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenThread {
    /// Channel id.
    pub channel_id: String,
    /// Channel name (the only text FCM alerts carry).
    pub channel_name: String,
    /// Root id.
    pub root_id: String,
    /// The latest message when the alert was sent.
    pub last_id: String,
    /// Its time (ISO).
    pub last_at: String,
}

/// Notification category the apps give Settle / Snooze buttons.
pub const THREAD_CATEGORY: &str = "HIVE_THREAD";

/// What one pass decided.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// Alerts to send.
    pub alerts: Vec<Alert>,
    /// Badge to send without an alert (only when no alert carries it).
    pub badge_only: Option<i64>,
    /// The Needs-you count.
    pub badge: i64,
}

fn clip(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn alert_for(thread: &TriageThread) -> Alert {
    let topic = thread.title.clone().unwrap_or_else(|| clip(&thread.root_snippet, 60));
    let title =
        if topic.is_empty() { thread.channel_name.clone() } else { format!("{} · {}", thread.channel_name, topic) };
    let body = clip(&format!("{}: {}", thread.last_label, thread.last_snippet), BODY_CHARS);
    let open = OpenThread {
        channel_id: thread.channel_id.clone(),
        channel_name: thread.channel_name.clone(),
        root_id: thread.root_id.clone(),
        last_id: thread.last_id.clone(),
        last_at: thread.last_at.clone(),
    };
    Alert { title, body, open: Some(open), sound: PushSound::for_thread(thread) }
}

/// Decide this pass's pushes and update `file.notified` / `file.badge`.
/// The first pass (no badge yet) only records the current state, so turning
/// pushes on never floods the phone with the backlog.
pub fn plan(file: &mut PushFile, payload: &TriagePayload, owners: &[String], now: i64) -> Plan {
    let badge = payload.needs_you;
    let first = file.badge.is_none();
    let mut fresh: Vec<&TriageThread> = Vec::new();
    for thread in &payload.threads {
        if thread.status != TriageStatus::NeedsYou || owners.iter().any(|o| o == &thread.last_pubkey) {
            continue;
        }
        if file.notified.get(&thread.root_id).is_some_and(|n| n.last_id == thread.last_id) {
            continue;
        }
        file.notified.insert(thread.root_id.clone(), Notified { last_id: thread.last_id.clone(), at: iso_ms(now) });
        if !first {
            fresh.push(thread);
        }
    }
    file.notified.retain(|_, n| parse_ms(&n.at).is_some_and(|at| now - at < FORGET_MS));
    let previous = file.badge.replace(badge);
    if first {
        return Plan { badge, ..Plan::default() };
    }
    fresh.sort_by(|a, b| b.last_at.cmp(&a.last_at));
    let alerts = if fresh.len() > SUMMARY_OVER {
        let sound = if fresh.iter().all(|t| t.report_kind == Some(ReportKind::Done)) {
            PushSound::Done
        } else {
            PushSound::NeedsYou
        };
        vec![Alert {
            title: "Hive".into(),
            body: format!("{} threads have new replies for you", fresh.len()),
            open: None,
            sound,
        }]
    } else {
        fresh.iter().map(|t| alert_for(t)).collect()
    };
    let badge_only = (alerts.is_empty() && previous != Some(badge)).then_some(badge);
    Plan { alerts, badge_only, badge }
}

/// The APNs JSON body for an alert.
pub fn alert_body(alert: &Alert, badge: i64) -> Value {
    let mut body = json!({
        "aps": {
            "alert": { "title": alert.title, "body": alert.body },
            "badge": badge,
            "sound": alert.sound.apns_name(),
        }
    });
    if let Some(open) = &alert.open {
        body["aps"]["thread-id"] = json!(open.root_id);
        body["aps"]["category"] = json!(THREAD_CATEGORY);
        body["channelId"] = json!(open.channel_id);
        body["rootId"] = json!(open.root_id);
        body["lastId"] = json!(open.last_id);
        body["lastAt"] = json!(open.last_at);
    }
    body
}

/// The FCM data for an alert. Data-only, so the app builds the notification
/// (with Settle / Snooze) itself; no message text, only the channel name.
pub fn fcm_data(alert: &Alert, badge: i64) -> BTreeMap<String, String> {
    let mut data = BTreeMap::from([
        ("title".to_string(), "Hive".to_string()),
        ("badge".into(), badge.to_string()),
        ("sound".into(), alert.sound.fcm_name().into()),
    ]);
    match &alert.open {
        Some(open) => {
            data.insert("kind".into(), "thread".into());
            data.insert("body".into(), format!("New reply in #{}", open.channel_name));
            data.insert("channelId".into(), open.channel_id.clone());
            data.insert("rootId".into(), open.root_id.clone());
            data.insert("lastId".into(), open.last_id.clone());
            data.insert("lastAt".into(), open.last_at.clone());
        }
        None => {
            // Summaries are already text-free ("5 threads have new replies").
            data.insert("kind".into(), "summary".into());
            data.insert("body".into(), alert.body.clone());
        }
    }
    data
}

/// `push.json` beside `triage.json`.
pub fn push_path(state: &AppState) -> PathBuf {
    state.config.state_dir().join("push.json")
}

async fn read_file(path: &std::path::Path) -> PushFile {
    match read_json(path).await {
        Ok(Some(raw)) => serde_json::from_value(raw).unwrap_or_else(|error| {
            tracing::warn!(%error, "push.json unreadable; starting empty");
            PushFile::default()
        }),
        Ok(None) => PushFile::default(),
        Err(error) => {
            tracing::warn!(%error, "push.json unreadable; starting empty");
            PushFile::default()
        }
    }
}

/// Change `push.json` under its writer lock.
pub async fn update_file<T>(path: &std::path::Path, change: impl FnOnce(&mut PushFile) -> T) -> Res<T> {
    let lock = lock_for(path);
    let _guard = lock.lock().await;
    let mut file = read_file(path).await;
    let before = file.clone();
    let out = change(&mut file);
    if file != before {
        write_json_atomic(path, &file).await?;
    }
    Ok(out)
}

/// Is `token` a plausible APNs device token (hex, 32–200 bytes)?
pub fn valid_device_token(token: &str) -> bool {
    (64..=400).contains(&token.len()) && token.len().is_multiple_of(2) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Is `token` a plausible FCM registration token? They are opaque, case
/// sensitive and about 150–200 characters today.
pub fn valid_fcm_token(token: &str) -> bool {
    (32..=4096).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_:".contains(&b))
}

/// Sends to APNs with a cached ES256 provider token.
pub struct Apns {
    settings: ApnsSettings,
    key: SigningKey,
    client: reqwest::Client,
    token: Mutex<Option<(i64, String)>>,
}

/// Why a send failed.
#[derive(Debug)]
pub enum SendError {
    /// The token is dead; forget the device.
    Gone(String),
    /// Anything else.
    Other(String),
}

impl Apns {
    /// Load the key. Errors when the file is missing or not a P-256 PKCS#8 key.
    pub fn new(settings: ApnsSettings) -> Res<Self> {
        let pem = std::fs::read_to_string(&settings.key_file)
            .map_err(|e| Error::new(format!("cannot read {}: {e}", settings.key_file.display())))?;
        let key = SigningKey::from_pkcs8_pem(&pem).map_err(|e| Error::new(format!("invalid APNs key: {e}")))?;
        let client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(Self { settings, key, client, token: Mutex::new(None) })
    }

    fn provider_token(&self) -> String {
        let now = now_ms() / 1000;
        let mut cached = self.token.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, token)) = cached.as_ref() {
            if now - at < TOKEN_LIFE_SECS {
                return token.clone();
            }
        }
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = b64.encode(json!({ "alg": "ES256", "kid": self.settings.key_id }).to_string());
        let claims = b64.encode(json!({ "iss": self.settings.team_id, "iat": now }).to_string());
        let input = format!("{header}.{claims}");
        let signature: Signature = self.key.sign(input.as_bytes());
        let token = format!("{input}.{}", b64.encode(signature.to_bytes()));
        *cached = Some((now, token.clone()));
        token
    }

    /// Send one notification.
    pub async fn send(
        &self,
        device_token: &str,
        environment: PushEnvironment,
        body: &Value,
        collapse_id: Option<&str>,
    ) -> Result<(), SendError> {
        let Some(host) = environment.apns_host() else {
            return Err(SendError::Other("not an APNs device".into()));
        };
        let mut request = self
            .client
            .post(format!("{host}/3/device/{device_token}"))
            .header("authorization", format!("bearer {}", self.provider_token()))
            .header("apns-topic", &self.settings.topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", if body["aps"].get("alert").is_some() { "10" } else { "5" })
            .json(body);
        if let Some(id) = collapse_id {
            request = request.header("apns-collapse-id", id);
        }
        let response = request.send().await.map_err(|e| SendError::Other(e.to_string()))?;
        let status = response.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        let reason = response
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        if status == 410 || reason == "BadDeviceToken" || reason == "Unregistered" || reason == "DeviceTokenNotForTopic"
        {
            return Err(SendError::Gone(format!("{status} {reason}")));
        }
        Err(SendError::Other(format!("{status} {reason}")))
    }
}

/// Sends FCM v1 data messages as the service account.
pub struct Fcm {
    auth: GoogleToken,
    client: reqwest::Client,
}

impl Fcm {
    /// Load the service account. Errors when the file is missing or its key
    /// is not a PKCS#8 RSA key.
    pub fn new(settings: FcmSettings) -> Res<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(Self { auth: GoogleToken::new(&settings.service_account_file, FCM_SCOPE)?, client })
    }

    /// Send one high-priority data message.
    pub async fn send(&self, device_token: &str, data: &BTreeMap<String, String>) -> Result<(), SendError> {
        let body = json!({
            "message": {
                "token": device_token,
                "data": data,
                "android": { "priority": "high", "ttl": "86400s" },
            }
        });
        let token = self.auth.get().await.map_err(|e| SendError::Other(e.to_string()))?;
        let response = self
            .client
            .post(format!("https://fcm.googleapis.com/v1/projects/{}/messages:send", self.auth.project_id))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|e| SendError::Other(e.to_string()))?;
        let status = response.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        if status == 401 {
            self.auth.forget().await;
        }
        let error = response.json::<Value>().await.ok().and_then(|v| v.get("error").cloned()).unwrap_or_default();
        Err(fcm_error(status, &error))
    }
}

/// Classify an FCM v1 error: dead tokens are forgotten, the rest retried.
fn fcm_error(status: u16, error: &Value) -> SendError {
    let code = error["details"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|d| d.get("errorCode").and_then(Value::as_str))
        .unwrap_or_default();
    let message = error.get("message").and_then(Value::as_str).unwrap_or_default();
    let reason = format!("{status} {code} {message}");
    let bad_token = code == "INVALID_ARGUMENT" && message.contains("registration token");
    if status == 404 || code == "UNREGISTERED" || code == "SENDER_ID_MISMATCH" || bad_token {
        SendError::Gone(reason)
    } else {
        SendError::Other(reason)
    }
}

/// The running service, shared through [`AppState`].
#[derive(Default)]
pub struct PushService {
    apns: std::sync::OnceLock<std::sync::Arc<Apns>>,
    fcm: std::sync::OnceLock<std::sync::Arc<Fcm>>,
}

impl PushService {
    /// The APNs sender, once configured.
    pub fn apns(&self) -> Option<std::sync::Arc<Apns>> {
        self.apns.get().cloned()
    }

    /// The FCM sender, once configured.
    pub fn fcm(&self) -> Option<std::sync::Arc<Fcm>> {
        self.fcm.get().cloned()
    }

    /// Can devices on `environment` be reached?
    pub fn enabled(&self, environment: PushEnvironment) -> bool {
        match environment {
            PushEnvironment::Fcm => self.fcm.get().is_some(),
            PushEnvironment::Sandbox | PushEnvironment::Production => self.apns.get().is_some(),
        }
    }

    /// Start the worker. Does nothing when neither APNs nor FCM is configured.
    pub fn spawn(state: AppState) {
        if let Some(settings) = state.config.apns.clone() {
            match Apns::new(settings) {
                Ok(apns) => drop(state.push.apns.set(std::sync::Arc::new(apns))),
                Err(error) => tracing::warn!(%error, "APNs push off"),
            }
        }
        if let Some(settings) = state.config.fcm.clone() {
            match Fcm::new(settings) {
                Ok(fcm) => drop(state.push.fcm.set(std::sync::Arc::new(fcm))),
                Err(error) => tracing::warn!(%error, "FCM push off"),
            }
        }
        if state.push.apns.get().is_none() && state.push.fcm.get().is_none() {
            tracing::info!("push notifications off: neither APNs nor FCM is configured");
            return;
        }
        tokio::spawn(async move { run(state).await });
    }
}

/// One push to every device: the APNs body, and the FCM data (`None` for
/// pushes Android has no use for, such as badge-only updates).
pub struct Outgoing<'a> {
    /// APNs JSON body.
    pub apns: &'a Value,
    /// FCM data message.
    pub fcm: Option<&'a BTreeMap<String, String>>,
    /// `apns-collapse-id`.
    pub collapse_id: Option<&'a str>,
}

/// Drop the registrations of paired devices that are no longer paired.
/// Registrations made with the owner's own credential have no device id and stay.
fn drop_unpaired(devices: &mut BTreeMap<String, PushDevice>, paired: &BTreeSet<String>) {
    devices.retain(|_, device| device.hive_device_id.as_ref().is_none_or(|id| paired.contains(id)));
}

/// Forget push registrations left by revoked devices, so a lost phone stops
/// getting alerts. Returns the devices that may still be sent to.
pub async fn forget_unpaired(state: &AppState) -> Res<BTreeMap<String, PushDevice>> {
    let store = crate::auth::store::read_auth_store(&state.config.auth_store_path()).await?;
    let paired: BTreeSet<String> = store.devices.values().map(|device| device.id.clone()).collect();
    update_file(&push_path(state), |file| {
        drop_unpaired(&mut file.devices, &paired);
        file.devices.clone()
    })
    .await
}

/// Send to every registered device that is still paired; forget dead tokens.
pub async fn send_all(state: &AppState, out: Outgoing<'_>) -> usize {
    let path = push_path(state);
    let devices = match forget_unpaired(state).await {
        Ok(devices) => devices,
        Err(error) => {
            // Without the pairing list a revoked phone cannot be told apart.
            tracing::warn!(%error, "push skipped: could not check paired devices");
            return 0;
        }
    };
    let (apns, fcm) = (state.push.apns(), state.push.fcm());
    let mut sent = 0;
    let mut gone = Vec::new();
    for (token, device) in &devices {
        let result = match device.environment {
            PushEnvironment::Fcm => match (&fcm, out.fcm) {
                (Some(fcm), Some(data)) => fcm.send(token, data).await,
                _ => continue,
            },
            environment => match &apns {
                Some(apns) => apns.send(token, environment, out.apns, out.collapse_id).await,
                None => continue,
            },
        };
        match result {
            Ok(()) => sent += 1,
            Err(SendError::Gone(reason)) => {
                tracing::info!(device = %device.device_name, %reason, "push token gone; forgetting it");
                gone.push(token.clone());
            }
            Err(SendError::Other(reason)) => {
                tracing::warn!(device = %device.device_name, %reason, "push failed");
            }
        }
    }
    if !gone.is_empty() {
        let _ = update_file(&path, |file| gone.iter().for_each(|t| drop(file.devices.remove(t)))).await;
    }
    sent
}

async fn run(state: AppState) {
    let path = push_path(&state);
    let mut owners = vec![state.config.owner_pubkey.clone()];
    owners.extend(state.config.owner_aliases.iter().cloned());
    let mut data_cursor = String::new();
    loop {
        tokio::time::sleep(POLL).await;
        match state.changes.sample(&state).await {
            Ok(snapshot) if snapshot.data_cursor == data_cursor => continue,
            Ok(snapshot) => data_cursor = snapshot.data_cursor,
            Err(error) => {
                tracing::warn!(%error, "push: change check failed");
                continue;
            }
        }
        let now = now_ms();
        let since = state.changes.data_since();
        let cache = state.triage_facts.as_ref();
        let loaded = crate::db::load::load_triage_cached(state.relay.as_ref(), &state.config, now, cache, since).await;
        let mut payload = match loaded {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(%error, "push: could not load triage");
                continue;
            }
        };
        state.titles.apply(&mut payload, now);
        let planned = match update_file(&path, |file| plan(file, &payload, &owners, now)).await {
            Ok(planned) => planned,
            Err(error) => {
                tracing::warn!(%error, "push: could not save push.json");
                continue;
            }
        };
        for alert in &planned.alerts {
            let collapse = alert.open.as_ref().map(|open| open.root_id.as_str());
            let (apns, fcm) = (alert_body(alert, planned.badge), fcm_data(alert, planned.badge));
            let sent = send_all(&state, Outgoing { apns: &apns, fcm: Some(&fcm), collapse_id: collapse }).await;
            // No title here: it names the project and thread, and logs are kept.
            tracing::info!(sent, "push alert");
        }
        if let Some(badge) = planned.badge_only {
            let apns = json!({ "aps": { "badge": badge } });
            send_all(&state, Outgoing { apns: &apns, fcm: None, collapse_id: Some("hive-badge") }).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triage::model::{ChannelPriority, TriageCounts};

    fn thread(root: &str, last: &str, status: TriageStatus, by: &str) -> TriageThread {
        TriageThread {
            root_id: root.into(),
            channel_id: "c1".into(),
            channel_name: "buzz-ui".into(),
            channel_type: "stream".into(),
            root_at: "2026-10-11T00:00:00.000Z".into(),
            root_snippet: "root text".into(),
            title: Some("Phone alerts".into()),
            root_pubkey: by.into(),
            last_id: last.into(),
            last_at: format!("2026-10-11T00:00:0{}.000Z", last.len() % 10),
            last_pubkey: by.into(),
            last_snippet: "the reply".into(),
            owner_last_at: None,
            mention_last_id: None,
            mention_last_at: None,
            report_kind: None,
            open_ask: None,
            assignees: Vec::new(),
            assignee_done_at: None,
            count: 2,
            status,
            warm: false,
            last_label: "AgentA".into(),
            root_label: "Owner".into(),
            assignee_labels: Vec::new(),
            priority: ChannelPriority::Normal,
            settled_at: None,
            snooze_until: None,
            pinned: false,
            follow_up: None,
            waiting: None,
            proposal: None,
        }
    }

    fn payload(threads: Vec<TriageThread>) -> TriagePayload {
        let needs_you = threads.iter().filter(|t| t.status == TriageStatus::NeedsYou).count() as i64;
        TriagePayload {
            revision: 1,
            generated_at: String::new(),
            needs_you,
            counts: TriageCounts::default(),
            threads,
            channels: Vec::new(),
            seeds: Vec::new(),
        }
    }

    const NOW: i64 = 1_791_700_000_000;
    const OWNER: &str = "owner";

    #[test]
    fn a_revoked_device_loses_its_registration() {
        let device = |id: Option<&str>| PushDevice {
            environment: PushEnvironment::Production,
            device_name: "phone".into(),
            hive_device_id: id.map(str::to_string),
            registered_at: String::new(),
        };
        let mut devices = BTreeMap::from([
            ("kept".to_string(), device(Some("paired"))),
            ("lost".to_string(), device(Some("revoked"))),
            ("owner".to_string(), device(None)),
        ]);
        drop_unpaired(&mut devices, &BTreeSet::from(["paired".to_string()]));
        assert_eq!(devices.keys().collect::<Vec<_>>(), ["kept", "owner"]);
    }

    #[test]
    fn first_pass_records_without_alerting() {
        let mut file = PushFile::default();
        let p = payload(vec![thread("r1", "e1", TriageStatus::NeedsYou, "agent-a")]);
        let planned = plan(&mut file, &p, &[OWNER.into()], NOW);
        assert!(planned.alerts.is_empty() && planned.badge_only.is_none());
        assert_eq!(file.badge, Some(1));
        assert_eq!(file.notified["r1"].last_id, "e1");
    }

    #[test]
    fn new_reply_alerts_once() {
        let mut file = PushFile::default();
        let owners = [OWNER.to_string()];
        plan(&mut file, &payload(vec![thread("r1", "e1", TriageStatus::NeedsYou, "agent-a")]), &owners, NOW);
        let next = payload(vec![thread("r1", "e2", TriageStatus::NeedsYou, "agent-a")]);
        let planned = plan(&mut file, &next, &owners, NOW);
        assert_eq!(planned.alerts.len(), 1);
        assert_eq!(planned.alerts[0].title, "buzz-ui · Phone alerts");
        assert_eq!(planned.alerts[0].body, "AgentA: the reply");
        let open = planned.alerts[0].open.as_ref().expect("opens the thread");
        assert_eq!((open.channel_id.as_str(), open.root_id.as_str(), open.last_id.as_str()), ("c1", "r1", "e2"));
        assert!(plan(&mut file, &next, &owners, NOW).alerts.is_empty());
    }

    #[test]
    fn skips_owner_posts_and_other_statuses() {
        let mut file = PushFile { badge: Some(0), ..PushFile::default() };
        let p = payload(vec![
            thread("r1", "e1", TriageStatus::NeedsYou, OWNER),
            thread("r2", "e2", TriageStatus::InFlight, "agent-a"),
            thread("r3", "e3", TriageStatus::Settled, "agent-a"),
        ]);
        let planned = plan(&mut file, &p, &[OWNER.into()], NOW);
        assert!(planned.alerts.is_empty());
        assert_eq!(planned.badge_only, Some(1));
    }

    #[test]
    fn badge_only_when_count_changes() {
        let mut file = PushFile::default();
        let owners = [OWNER.to_string()];
        let two = payload(vec![
            thread("r1", "e1", TriageStatus::NeedsYou, "agent-a"),
            thread("r2", "e2", TriageStatus::NeedsYou, "agent-a"),
        ]);
        plan(&mut file, &two, &owners, NOW);
        let one = payload(vec![
            thread("r1", "e1", TriageStatus::NeedsYou, "agent-a"),
            thread("r2", "e2", TriageStatus::Settled, "agent-a"),
        ]);
        let planned = plan(&mut file, &one, &owners, NOW);
        assert!(planned.alerts.is_empty());
        assert_eq!(planned.badge_only, Some(1));
        assert_eq!(plan(&mut file, &one, &owners, NOW).badge_only, None);
    }

    #[test]
    fn many_new_threads_become_one_summary() {
        let mut file = PushFile { badge: Some(0), ..PushFile::default() };
        let p = payload(
            (0..5).map(|i| thread(&format!("r{i}"), &format!("e{i}"), TriageStatus::NeedsYou, "agent-a")).collect(),
        );
        let planned = plan(&mut file, &p, &[OWNER.into()], NOW);
        assert_eq!(planned.alerts.len(), 1);
        assert_eq!(planned.alerts[0].body, "5 threads have new replies for you");
        assert_eq!(planned.alerts[0].open, None);
    }

    #[test]
    fn old_entries_are_forgotten() {
        let mut file = PushFile { badge: Some(0), ..PushFile::default() };
        file.notified.insert("old".into(), Notified { last_id: "x".into(), at: iso_ms(NOW - FORGET_MS - 1) });
        plan(&mut file, &payload(Vec::new()), &[OWNER.into()], NOW);
        assert!(file.notified.is_empty());
    }

    #[test]
    fn alert_body_has_route_and_badge() {
        let open = OpenThread {
            channel_id: "c".into(),
            channel_name: "misc".into(),
            root_id: "r".into(),
            last_id: "e".into(),
            last_at: "t0".into(),
        };
        let alert = Alert { title: "t".into(), body: "b".into(), open: Some(open), sound: PushSound::NeedsYou };
        let body = alert_body(&alert, 4);
        assert_eq!(body["aps"]["badge"], 4);
        assert_eq!(body["aps"]["sound"], "hive_needs_you.wav");
        assert_eq!(body["aps"]["thread-id"], "r");
        assert_eq!(body["aps"]["category"], THREAD_CATEGORY);
        assert_eq!((body["lastId"].as_str(), body["lastAt"].as_str()), (Some("e"), Some("t0")));
        assert_eq!(body["channelId"], "c");
        assert_eq!(body["rootId"], "r");
        let done_alert = Alert { open: None, sound: PushSound::Done, ..alert };
        let done_body = alert_body(&done_alert, 0);
        assert!(done_body.get("rootId").is_none());
        assert_eq!(done_body["aps"]["sound"], "hive_done.wav");
    }

    #[test]
    fn fcm_data_has_route_and_no_message_text() {
        let mut file = PushFile { badge: Some(0), ..PushFile::default() };
        let planned = plan(&mut file, &payload(vec![thread("r1", "e1", TriageStatus::NeedsYou, "agent-a")]), &[], NOW);
        let data = fcm_data(&planned.alerts[0], planned.badge);
        assert_eq!(data["kind"], "thread");
        assert_eq!(data["title"], "Hive");
        assert_eq!(data["body"], "New reply in #buzz-ui");
        assert_eq!((data["channelId"].as_str(), data["rootId"].as_str(), data["lastId"].as_str()), ("c1", "r1", "e1"));
        assert_eq!(data["badge"], "1");
        let all = data.values().cloned().collect::<Vec<_>>().join(" ");
        assert!(!all.contains("the reply") && !all.contains("Phone alerts") && !all.contains("root text"), "{all}");
        assert_eq!(data["sound"], "needs_you");
        let summary = Alert {
            title: "Hive".into(),
            body: "5 threads have new replies for you".into(),
            open: None,
            sound: PushSound::Done,
        };
        let data = fcm_data(&summary, 5);
        assert_eq!((data["kind"].as_str(), data["body"].as_str()), ("summary", "5 threads have new replies for you"));
        assert_eq!(data["sound"], "done");
        assert!(!data.contains_key("rootId"));
    }

    #[test]
    fn push_sound_distinguishes_done_from_urgent_and_summaries() {
        let mut file = PushFile { badge: Some(0), ..PushFile::default() };
        let mut done_t = thread("r-done", "e1", TriageStatus::NeedsYou, "agent");
        done_t.report_kind = Some(ReportKind::Done);
        let mut ask_t = thread("r-ask", "e2", TriageStatus::NeedsYou, "agent");
        ask_t.report_kind = Some(ReportKind::Question);
        let p = payload(vec![done_t, ask_t]);
        let first = plan(&mut file, &p, &[OWNER.into()], NOW);
        assert_eq!(first.alerts.len(), 2);
        let done_alert = first.alerts.iter().find(|a| a.open.as_ref().unwrap().root_id == "r-done").unwrap();
        let ask_alert = first.alerts.iter().find(|a| a.open.as_ref().unwrap().root_id == "r-ask").unwrap();
        assert_eq!(done_alert.sound, PushSound::Done);
        assert_eq!(ask_alert.sound, PushSound::NeedsYou);

        // Summary of all-done threads gets Done sound.
        let mut file_done = PushFile { badge: Some(0), ..PushFile::default() };
        let all_done: Vec<_> = (0..4)
            .map(|i| {
                let mut t = thread(&format!("d{i}"), &format!("m{i}"), TriageStatus::NeedsYou, "agent");
                t.report_kind = Some(ReportKind::Done);
                t
            })
            .collect();
        let res_done = plan(&mut file_done, &payload(all_done), &[OWNER.into()], NOW + 1_000);
        assert_eq!(res_done.alerts.len(), 1);
        assert_eq!(res_done.alerts[0].sound, PushSound::Done);

        // Summary with even one non-done thread gets NeedsYou sound.
        let mut file_mix = PushFile { badge: Some(0), ..PushFile::default() };
        let mut mixed: Vec<_> = (0..4)
            .map(|i| {
                let mut t = thread(&format!("x{i}"), &format!("m{i}"), TriageStatus::NeedsYou, "agent");
                t.report_kind = Some(ReportKind::Done);
                t
            })
            .collect();
        mixed[2].report_kind = Some(ReportKind::Review);
        let res_mix = plan(&mut file_mix, &payload(mixed), &[OWNER.into()], NOW + 2_000);
        assert_eq!(res_mix.alerts.len(), 1);
        assert_eq!(res_mix.alerts[0].sound, PushSound::NeedsYou);
    }

    #[test]
    fn fcm_tokens_are_checked() {
        assert!(valid_fcm_token("dQw4w9WgXcQ:APA91bH-abc_DEF123-xyz_7890-abcdefghijklmnop"));
        assert!(!valid_fcm_token("short"));
        assert!(!valid_fcm_token(&format!("{}/x", "a".repeat(40))));
        assert!(!valid_fcm_token(&format!("{} x", "a".repeat(40))));
    }

    #[test]
    fn fcm_errors_forget_only_dead_tokens() {
        let unregistered = json!({ "details": [{ "errorCode": "UNREGISTERED" }] });
        assert!(matches!(fcm_error(404, &unregistered), SendError::Gone(_)));
        let bad = json!({ "message": "The registration token is not a valid FCM registration token",
            "details": [{ "errorCode": "INVALID_ARGUMENT" }] });
        assert!(matches!(fcm_error(400, &bad), SendError::Gone(_)));
        let payload =
            json!({ "message": "Invalid value at 'message.data'", "details": [{ "errorCode": "INVALID_ARGUMENT" }] });
        assert!(matches!(fcm_error(400, &payload), SendError::Other(_)));
        assert!(matches!(fcm_error(503, &json!({})), SendError::Other(_)));
    }

    #[test]
    fn fcm_assertion_is_signed_rs256() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("sa.json");
        let account = json!({
            "project_id": "hive-test",
            "client_email": "push@hive-test.iam.gserviceaccount.com",
            "private_key": include_str!("../tests/fixtures/fcm_test_key.pem"),
        });
        std::fs::write(&file, account.to_string()).expect("write");
        let fcm = Fcm::new(FcmSettings { service_account_file: file }).expect("fcm");
        assert_eq!(fcm.auth.token_uri, "https://oauth2.googleapis.com/token");
        let jwt = fcm.auth.assertion(1_000).expect("assertion");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: Value = serde_json::from_slice(&b64.decode(parts[0]).expect("b64")).expect("json");
        assert_eq!(header["alg"], "RS256");
        let claims: Value = serde_json::from_slice(&b64.decode(parts[1]).expect("b64")).expect("json");
        assert_eq!(claims["iss"], "push@hive-test.iam.gserviceaccount.com");
        assert_eq!(claims["scope"], FCM_SCOPE);
        assert_eq!((claims["iat"].as_i64(), claims["exp"].as_i64()), (Some(1_000), Some(4_600)));
        let public = ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            fcm.auth.key.public().as_ref().to_vec(),
        );
        public
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &b64.decode(parts[2]).expect("b64"))
            .expect("verifies");
    }

    #[test]
    fn device_tokens_are_checked() {
        assert!(valid_device_token(&"ab".repeat(32)));
        assert!(!valid_device_token("abc"));
        assert!(!valid_device_token(&"zz".repeat(32)));
    }

    #[test]
    fn provider_token_is_signed_es256() {
        let dir = tempfile::tempdir().expect("dir");
        let key = SigningKey::from_bytes(&[7u8; 32].into()).expect("key");
        let pem = p256::pkcs8::EncodePrivateKey::to_pkcs8_pem(&key, Default::default()).expect("pem");
        let file = dir.path().join("k.p8");
        std::fs::write(&file, pem.as_bytes()).expect("write");
        let apns = Apns::new(ApnsSettings {
            key_file: file,
            key_id: "KEY123".into(),
            team_id: "TEAM45".into(),
            topic: "au.net.x.hive2pad".into(),
        })
        .expect("apns");
        let token = apns.provider_token();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: Value = serde_json::from_slice(&b64.decode(parts[0]).expect("b64")).expect("json");
        assert_eq!(header["kid"], "KEY123");
        let claims: Value = serde_json::from_slice(&b64.decode(parts[1]).expect("b64")).expect("json");
        assert_eq!(claims["iss"], "TEAM45");
        use p256::ecdsa::signature::Verifier;
        let sig = Signature::from_slice(&b64.decode(parts[2]).expect("b64")).expect("sig");
        key.verifying_key().verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig).expect("verifies");
        assert_eq!(apns.provider_token(), token);
    }
}
