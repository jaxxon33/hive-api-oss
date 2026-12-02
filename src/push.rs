//! Push notifications to the owner's iPhone and iPad (APNs).
//!
//! The apps register their APNs device token with `POST /api/push/register`.
//! A background worker watches the triage list: when a thread that needs the
//! owner gets a new latest message from someone else, every registered device
//! gets an alert that opens the thread. The app badge is the Needs-you count;
//! when only the count changes (a settle elsewhere), a badge-only push keeps
//! it right. State lives in `push.json` beside `triage.json`.
//!
//! Off unless `HIVE_APNS_KEY_FILE`, `HIVE_APNS_KEY_ID` and `HIVE_APNS_TEAM_ID`
//! are set.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Error, Res};
use crate::jstime::{iso_ms, now_ms, parse_ms};
use crate::state::AppState;
use crate::state_file::{lock_for, read_json, write_json_atomic};
use crate::triage::model::{TriagePayload, TriageStatus, TriageThread};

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

/// APNs server for a device token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PushEnvironment {
    /// Development-signed builds (how the apps are installed today).
    Sandbox,
    /// App Store / TestFlight builds.
    Production,
}

impl PushEnvironment {
    fn host(self) -> &'static str {
        match self {
            Self::Sandbox => "https://api.sandbox.push.apple.com",
            Self::Production => "https://api.push.apple.com",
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
    /// APNs device token (lowercase hex) → device.
    #[serde(default)]
    pub devices: BTreeMap<String, PushDevice>,
    /// Root id → latest alerted message.
    #[serde(default)]
    pub notified: BTreeMap<String, Notified>,
    /// The badge last sent; `None` until the first pass.
    #[serde(default)]
    pub badge: Option<i64>,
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
}

/// The thread an alert opens, and the message it is about (for Settle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenThread {
    /// Channel id.
    pub channel_id: String,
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
        root_id: thread.root_id.clone(),
        last_id: thread.last_id.clone(),
        last_at: thread.last_at.clone(),
    };
    Alert { title, body, open: Some(open) }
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
        vec![Alert {
            title: "Hive".into(),
            body: format!("{} threads have new replies for you", fresh.len()),
            open: None,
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
            "sound": "default",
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
        let mut request = self
            .client
            .post(format!("{}/3/device/{device_token}", environment.host()))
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

/// The running service, shared through [`AppState`].
#[derive(Default)]
pub struct PushService {
    apns: std::sync::OnceLock<std::sync::Arc<Apns>>,
}

impl PushService {
    /// The sender, once configured.
    pub fn apns(&self) -> Option<std::sync::Arc<Apns>> {
        self.apns.get().cloned()
    }

    /// Start the worker. Does nothing when APNs is not configured.
    pub fn spawn(state: AppState) {
        let Some(settings) = state.config.apns.clone() else {
            tracing::info!("push notifications off: APNs is not configured");
            return;
        };
        let apns = match Apns::new(settings) {
            Ok(apns) => std::sync::Arc::new(apns),
            Err(error) => {
                tracing::warn!(%error, "push notifications off");
                return;
            }
        };
        let _ = state.push.apns.set(apns.clone());
        tokio::spawn(async move { run(state, apns).await });
    }
}

/// Send `body` to every registered device; forget dead tokens.
pub async fn send_all(state: &AppState, apns: &Apns, body: &Value, collapse_id: Option<&str>) -> usize {
    let path = push_path(state);
    let devices = read_file(&path).await.devices;
    let mut sent = 0;
    let mut gone = Vec::new();
    for (token, device) in &devices {
        match apns.send(token, device.environment, body, collapse_id).await {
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

async fn run(state: AppState, apns: std::sync::Arc<Apns>) {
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
        let mut payload = match crate::db::load::load_triage(state.relay.as_ref(), &state.config, now).await {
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
            let sent = send_all(&state, &apns, &alert_body(alert, planned.badge), collapse).await;
            tracing::info!(title = %alert.title, sent, "push alert");
        }
        if let Some(badge) = planned.badge_only {
            send_all(&state, &apns, &json!({ "aps": { "badge": badge } }), Some("hive-badge")).await;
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
            last_label: "Sol".into(),
            root_label: "Paul".into(),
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
    fn first_pass_records_without_alerting() {
        let mut file = PushFile::default();
        let p = payload(vec![thread("r1", "e1", TriageStatus::NeedsYou, "sol")]);
        let planned = plan(&mut file, &p, &[OWNER.into()], NOW);
        assert!(planned.alerts.is_empty() && planned.badge_only.is_none());
        assert_eq!(file.badge, Some(1));
        assert_eq!(file.notified["r1"].last_id, "e1");
    }

    #[test]
    fn new_reply_alerts_once() {
        let mut file = PushFile::default();
        let owners = [OWNER.to_string()];
        plan(&mut file, &payload(vec![thread("r1", "e1", TriageStatus::NeedsYou, "sol")]), &owners, NOW);
        let next = payload(vec![thread("r1", "e2", TriageStatus::NeedsYou, "sol")]);
        let planned = plan(&mut file, &next, &owners, NOW);
        assert_eq!(planned.alerts.len(), 1);
        assert_eq!(planned.alerts[0].title, "buzz-ui · Phone alerts");
        assert_eq!(planned.alerts[0].body, "Sol: the reply");
        let open = planned.alerts[0].open.as_ref().expect("opens the thread");
        assert_eq!((open.channel_id.as_str(), open.root_id.as_str(), open.last_id.as_str()), ("c1", "r1", "e2"));
        assert!(plan(&mut file, &next, &owners, NOW).alerts.is_empty());
    }

    #[test]
    fn skips_owner_posts_and_other_statuses() {
        let mut file = PushFile { badge: Some(0), ..PushFile::default() };
        let p = payload(vec![
            thread("r1", "e1", TriageStatus::NeedsYou, OWNER),
            thread("r2", "e2", TriageStatus::InFlight, "sol"),
            thread("r3", "e3", TriageStatus::Settled, "sol"),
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
            thread("r1", "e1", TriageStatus::NeedsYou, "sol"),
            thread("r2", "e2", TriageStatus::NeedsYou, "sol"),
        ]);
        plan(&mut file, &two, &owners, NOW);
        let one = payload(vec![
            thread("r1", "e1", TriageStatus::NeedsYou, "sol"),
            thread("r2", "e2", TriageStatus::Settled, "sol"),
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
            (0..5).map(|i| thread(&format!("r{i}"), &format!("e{i}"), TriageStatus::NeedsYou, "sol")).collect(),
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
        let open =
            OpenThread { channel_id: "c".into(), root_id: "r".into(), last_id: "e".into(), last_at: "t0".into() };
        let alert = Alert { title: "t".into(), body: "b".into(), open: Some(open) };
        let body = alert_body(&alert, 4);
        assert_eq!(body["aps"]["badge"], 4);
        assert_eq!(body["aps"]["thread-id"], "r");
        assert_eq!(body["aps"]["category"], THREAD_CATEGORY);
        assert_eq!((body["lastId"].as_str(), body["lastAt"].as_str()), (Some("e"), Some("t0")));
        assert_eq!(body["channelId"], "c");
        assert_eq!(body["rootId"], "r");
        assert!(alert_body(&Alert { open: None, ..alert }, 0).get("rootId").is_none());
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
