//! Displays: put one picture, video or page on a TV from Hive.
//!
//! Two kinds, one list:
//! - **web**: anything with a browser. It opens `/tv`, shows a code, and the
//!   owner types that code into Hive. Works on any server the display can reach.
//! - **bridge**: a TV behind an optional bridge service (`HIVE_DISPLAY_BRIDGE_URL`)
//!   that can also turn it on and off. See `docs/DISPLAYS.md`.
//!
//! A display never holds a Hive credential that can read anything. It is given
//! a random, expiring *ticket* for the one item sent to it, and sending
//! something else (or stopping) ends the ticket.

mod bridge;
pub mod pages;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use bridge::{Bridge, BridgeScreen, BridgeStatus};

use crate::auth::pairing::{clean_label, new_user_code};
use crate::auth::store::{random_bytes, sha256_hex};
use crate::error::{ApiError, Error, Res};
use crate::jstime::{iso_ms, now_ms};
use crate::state_file::write_json_atomic;

/// How long a code on a TV can be used.
const CODE_MS: i64 = 10 * 60_000;
/// Codes waiting at once; expired codes are pruned first and per-client limits stop eviction floods.
const MAX_PENDING: usize = 64;
/// Maximum simultaneous pending TV codes allowed from a single client key.
const MAX_PENDING_PER_CLIENT: usize = 2;
const MAX_DISPLAYS: usize = 20;
/// How long an item stays available to the display it was sent to.
const TICKET_MS: i64 = 12 * 60 * 60_000;
/// A display that has not called in for this long is not connected.
const ALIVE_MS: i64 = 12_000;
/// How long "Sending" lasts before Hive admits it cannot confirm.
const SENDING_MS: i64 = 60_000;
/// How long a TV that was just woken gets to open the receiver and call in.
const OPENING_MS: i64 = 20_000;
/// Prefix of bridge display ids, so they never clash with paired ones.
const BRIDGE_PREFIX: &str = "bridge-";

/// What a ticket opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A relay image, by its media bucket key.
    Image {
        /// `<sha256>.<ext>`.
        key: String,
        /// The type for its extension.
        content_type: String,
    },
    /// A Google Drive video.
    Video {
        /// Drive file id.
        id: String,
        /// Type the player is told.
        mime_type: String,
    },
    /// A web page, opened by the display itself.
    Link {
        /// Absolute http(s) URL.
        url: String,
    },
}

/// What kind of thing is on a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ShowingKind {
    /// A picture from a thread.
    Image,
    /// A video.
    Video,
    /// A web page.
    Link,
    /// Something Hive did not send (a bridge can be used by other programs).
    Other,
}

impl Item {
    fn kind(&self) -> ShowingKind {
        match self {
            Self::Image { .. } => ShowingKind::Image,
            Self::Video { .. } => ShowingKind::Video,
            Self::Link { .. } => ShowingKind::Link,
        }
    }
}

/// What a display is doing, as far as Hive can prove.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayState {
    /// Off, or not connected to Hive.
    Offline,
    /// A bridge TV that is on but showing something else.
    InUse,
    /// Connected, with nothing on it.
    Ready,
    /// Sent; the display has not confirmed it yet.
    Sending,
    /// The page on the display reports that the item is showing.
    Displayed,
    /// The display switched to it, but nothing can prove what is on the glass.
    Unconfirmed,
    /// Turning off.
    TurningOff,
}

/// What is on a display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Showing {
    /// Kind of item.
    pub kind: ShowingKind,
    /// Short name for the list.
    pub title: String,
    /// When it was sent.
    pub since: Option<String>,
}

/// One display, as the apps list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayView {
    /// Stable id.
    pub id: String,
    /// Name, e.g. "Lounge TV".
    pub name: String,
    /// Hive can turn it on and off.
    pub can_power: bool,
    /// It was added with a code, so it can be renamed and removed here.
    pub can_edit: bool,
    /// State.
    pub state: DisplayState,
    /// The state in plain words.
    pub detail: String,
    /// What is on it.
    pub showing: Option<Showing>,
}

/// `GET /api/displays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayList {
    /// Displays: bridge ones first, then paired ones by age.
    pub displays: Vec<DisplayView>,
    /// The address to open on a new display.
    pub add_url: String,
}

/// A paired display, as stored in `displays.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Paired {
    id: String,
    name: String,
    token_hash: String,
    created_at: String,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    displays: Vec<Paired>,
}

struct Pending {
    code: String,
    expires: i64,
    client_key: Option<String>,
}

#[derive(Clone)]
struct Current {
    cmd: String,
    ticket: String,
    item: Item,
    title: String,
    since: i64,
}

/// The last thing a paired display said.
#[derive(Default)]
struct Beat {
    at: i64,
    cmd: Option<String>,
    ticks: u64,
    /// When `ticks` last went up for `cmd`.
    ticked_at: Option<i64>,
    secure: bool,
}

#[derive(Default)]
struct Runtime {
    current: Option<Current>,
    beat: Beat,
    waking: bool,
    /// When the bridge last finished waking it.
    woke_at: Option<i64>,
    turning_off: bool,
    /// Why the last wake or off did not work.
    problem: Option<String>,
}

#[derive(Default)]
struct Live {
    pending: HashMap<String, Pending>,
    runtime: HashMap<String, Runtime>,
    /// Last list the bridge gave, so its TVs stay listed when it is down.
    screens: Vec<BridgeScreen>,
}

/// What a display posts every few seconds.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BeatBody {
    /// The command it is on.
    #[serde(default)]
    pub cmd: Option<String>,
    /// How often the page for that command has reported itself visible.
    #[serde(default)]
    pub ticks: u64,
    /// It loaded Hive over HTTPS, so it cannot open plain http pages.
    #[serde(default)]
    pub secure: bool,
}

/// What it gets back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum BeatReply {
    /// Not added yet: show this code.
    #[serde(rename_all = "camelCase")]
    Pending {
        /// Code to type into Hive.
        code: String,
    },
    /// Added.
    Paired {
        /// Its name.
        name: String,
        /// Current command, or none.
        cmd: Option<String>,
        /// What to open for it.
        url: Option<String>,
        /// A page from outside Hive (kept from navigating the display away).
        foreign: bool,
    },
}

/// The displays of this server.
pub struct Displays {
    file: PathBuf,
    add_url: String,
    bridge: Option<Bridge>,
    paired: tokio::sync::Mutex<Option<Vec<Paired>>>,
    live: Mutex<Live>,
}

/// The page behind a ticket.
pub fn content_path(ticket: &str) -> String {
    format!("/api/displays/content/{ticket}")
}

fn title_for_link(url: &reqwest::Url) -> String {
    url.host_str().unwrap_or("Web page").trim_start_matches("www.").to_string()
}

/// Check a link and make it something a display can open. YouTube's own pages
/// refuse to load inside another page, so its video links become the player.
pub fn link_item(raw: &str) -> Result<(Item, String), ApiError> {
    let bad = || ApiError::new(400, "send a full web address starting with http:// or https://");
    if raw.len() > 2000 {
        return Err(ApiError::new(400, "that address is too long"));
    }
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(bad());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ApiError::new(400, "remove the user name and password from the address"));
    }
    if let Some(id) = youtube_id(&url) {
        let url = format!("https://www.youtube.com/embed/{id}?autoplay=1&rel=0");
        return Ok((Item::Link { url }, "YouTube".into()));
    }
    let title = title_for_link(&url);
    Ok((Item::Link { url: url.into() }, title))
}

fn youtube_id(url: &reqwest::Url) -> Option<String> {
    let parts: Vec<&str> = url.path_segments()?.collect();
    let id = match (url.host_str()?, parts.as_slice()) {
        ("youtu.be", [id, ..]) => (*id).to_string(),
        ("www.youtube.com" | "youtube.com" | "m.youtube.com", ["watch"]) => {
            url.query_pairs().find(|(k, _)| k == "v")?.1.into_owned()
        }
        ("www.youtube.com" | "youtube.com" | "m.youtube.com", ["shorts" | "live", id, ..]) => (*id).to_string(),
        _ => return None,
    };
    let ok = id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(id)
}

impl Displays {
    /// As configured for this server.
    pub fn from_config(config: &crate::config::Config) -> Self {
        let origin = config.public_origins.first().map(String::as_str).unwrap_or_default();
        let add_url = config.display_url.clone().unwrap_or_else(|| format!("{origin}/tv"));
        // The address was checked when the configuration was read.
        let bridge = config.display_bridge_url.as_deref().and_then(|url| Bridge::new(url).ok());
        Self::new(config.state_dir().join("displays.json"), add_url, bridge)
    }

    /// Displays kept in `file`, plus the bridge's when one is configured.
    pub fn new(file: PathBuf, add_url: String, bridge: Option<Bridge>) -> Self {
        Self { file, add_url, bridge, paired: tokio::sync::Mutex::default(), live: Mutex::default() }
    }

    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn paired(&self) -> Res<tokio::sync::MutexGuard<'_, Option<Vec<Paired>>>> {
        let mut guard = self.paired.lock().await;
        if guard.is_none() {
            let file = match crate::state_file::read_json(&self.file).await? {
                Some(value) => serde_json::from_value::<File>(value)?,
                None => File::default(),
            };
            *guard = Some(file.displays);
        }
        Ok(guard)
    }

    /// Change the stored list: written first, then used.
    async fn change<T>(&self, edit: impl FnOnce(&mut Vec<Paired>) -> Result<T, ApiError>) -> Result<T, ApiError> {
        let mut guard = self.paired().await.map_err(|e| ApiError::new(500, e))?;
        let mut next = guard.clone().unwrap_or_default();
        let out = edit(&mut next)?;
        let file = File { displays: next };
        write_json_atomic(&self.file, &file).await.map_err(|e| ApiError::new(500, e))?;
        *guard = Some(file.displays);
        Ok(out)
    }

    // ---- The display's side -------------------------------------------------

    /// A new display asks for a code. Returns its token; it is worth nothing
    /// until the owner types the code.
    pub fn start(&self) -> (String, String) {
        self.start_inner(None)
            .expect("unscoped display start always allocates a slot")
    }

    /// Scoped display start enforcing a per-client pending cap so one caller
    /// cannot flood `MAX_PENDING` and evict legitimate TV pairing codes off-screen.
    pub fn try_start_for_client(&self, client_key: &str) -> Result<(String, String), ApiError> {
        let trimmed = client_key.trim();
        let scope = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self.start_inner(scope)
    }

    fn start_inner(&self, client_key: Option<String>) -> Result<(String, String), ApiError> {
        let now = now_ms();
        let mut live = self.live();
        live.pending.retain(|_, p| p.expires > now);

        if let Some(ref key) = client_key {
            let active_for_client = live
                .pending
                .values()
                .filter(|p| p.client_key.as_deref() == Some(key.as_str()))
                .count();
            if active_for_client >= MAX_PENDING_PER_CLIENT {
                return Err(ApiError::new(
                    429,
                    "too many pending display codes from this client; try again shortly",
                ));
            }
        }

        if live.pending.len() >= MAX_PENDING {
            if client_key.is_some() {
                return Err(ApiError::new(
                    429,
                    "too many display pairing codes pending; try again shortly",
                ));
            }
            if let Some(oldest) = live.pending.iter().min_by_key(|(_, p)| p.expires).map(|(k, _)| k.clone()) {
                live.pending.remove(&oldest);
            }
        }

        let token = hex::encode(random_bytes::<32>());
        let mut code = new_user_code();
        for _ in 0..8 {
            if !live.pending.values().any(|p| p.code == code) {
                break;
            }
            code = new_user_code();
        }
        live.pending.insert(
            sha256_hex(&token),
            Pending {
                code: code.clone(),
                expires: now + CODE_MS,
                client_key,
            },
        );
        Ok((token, code))
    }

    /// A display calls in. `None`: the token is unknown (removed, or its code
    /// ran out), so it should start again.
    pub async fn beat(&self, token: &str, body: BeatBody) -> Res<Option<BeatReply>> {
        let hash = sha256_hex(token);
        let known = {
            let guard = self.paired().await?;
            guard.iter().flatten().find(|p| p.token_hash == hash).map(|p| (p.id.clone(), p.name.clone()))
        };
        let now = now_ms();
        let mut live = self.live();
        let Some((id, name)) = known else {
            return Ok(live
                .pending
                .get(&hash)
                .filter(|p| p.expires > now)
                .map(|p| BeatReply::Pending { code: p.code.clone() }));
        };
        let runtime = live.runtime.entry(id).or_default();
        if runtime.current.as_ref().is_some_and(|c| now - c.since > TICKET_MS) {
            runtime.current = None;
        }
        let last = &mut runtime.beat;
        let ticked = body.ticks > if last.cmd == body.cmd { last.ticks } else { 0 };
        last.ticked_at = match (ticked, last.cmd == body.cmd) {
            (true, _) => Some(now),
            (false, true) => last.ticked_at,
            (false, false) => None,
        };
        last.at = now;
        last.cmd = body.cmd;
        last.ticks = body.ticks;
        last.secure = body.secure;
        let current = runtime.current.as_ref();
        Ok(Some(BeatReply::Paired {
            name,
            cmd: current.map(|c| c.cmd.clone()),
            url: current.map(|c| match &c.item {
                Item::Link { url } => url.clone(),
                _ => content_path(&c.ticket),
            }),
            foreign: current.is_some_and(|c| matches!(c.item, Item::Link { .. })),
        }))
    }

    /// The item behind a live ticket.
    pub fn redeem(&self, ticket: &str) -> Option<Item> {
        let now = now_ms();
        let live = self.live();
        let current = live.runtime.values().filter_map(|r| r.current.as_ref());
        current.into_iter().find(|c| c.ticket == ticket && now - c.since <= TICKET_MS).map(|c| c.item.clone())
    }

    // ---- The owner's side ---------------------------------------------------

    /// Add the display that is showing `code`.
    pub async fn add(&self, code: &str, name: &str) -> Result<String, ApiError> {
        let now = now_ms();
        let hash = {
            let live = self.live();
            let found = live.pending.iter().find(|(_, p)| p.code == code && p.expires > now);
            found.map(|(hash, _)| hash.clone())
        }
        .ok_or_else(|| ApiError::new(404, "no display is showing that code (it may have changed)"))?;
        let name = display_name(name);
        let id = Uuid::new_v4().to_string();
        let record = Paired { id: id.clone(), name, token_hash: hash.clone(), created_at: iso_ms(now) };
        self.change(|all| {
            if all.len() >= MAX_DISPLAYS {
                return Err(ApiError::new(400, format!("at most {MAX_DISPLAYS} displays")));
            }
            if all.iter().any(|p| p.token_hash == record.token_hash) {
                return Err(ApiError::new(409, "that display was just added"));
            }
            all.push(record);
            Ok(())
        })
        .await?;
        self.live().pending.remove(&hash);
        Ok(id)
    }

    /// Rename a paired display.
    pub async fn rename(&self, id: &str, name: &str) -> Result<(), ApiError> {
        let name = display_name(name);
        self.change(|all| {
            all.iter_mut().find(|p| p.id == id).map(|p| p.name = name).ok_or_else(|| ApiError::new(404, NO_DISPLAY))
        })
        .await
    }

    /// Forget a paired display. Its token stops working at once.
    pub async fn remove(&self, id: &str) -> Result<(), ApiError> {
        self.change(|all| {
            let before = all.len();
            all.retain(|p| p.id != id);
            if all.len() == before {
                return Err(ApiError::new(404, NO_DISPLAY));
            }
            Ok(())
        })
        .await?;
        self.live().runtime.remove(id);
        Ok(())
    }

    /// Every display and what is on it.
    pub async fn list(&self) -> Result<DisplayList, ApiError> {
        let mut displays = self.list_bridge().await;
        let paired: Vec<Paired> = self.paired().await.map_err(|e| ApiError::new(500, e))?.clone().unwrap_or_default();
        let now = now_ms();
        let live = self.live();
        displays.extend(paired.into_iter().map(|p| {
            let (state, showing) = live.runtime.get(&p.id).map_or((DisplayState::Offline, None), |r| web_state(r, now));
            DisplayView {
                detail: detail(state, showing.as_ref(), false, None),
                id: p.id,
                name: p.name,
                can_power: false,
                can_edit: true,
                state,
                showing,
            }
        }));
        Ok(DisplayList { displays, add_url: self.add_url.clone() })
    }

    async fn list_bridge(&self) -> Vec<DisplayView> {
        let Some(bridge) = &self.bridge else { return Vec::new() };
        let fresh = bridge.screens().await;
        let down = fresh.is_err();
        if let Err(error) = &fresh {
            tracing::warn!(%error, "display bridge");
        }
        let screens = match fresh {
            Ok(screens) => {
                self.live().screens.clone_from(&screens);
                screens
            }
            Err(_) => self.live().screens.clone(),
        };
        let statuses = futures_util::future::join_all(screens.iter().map(|s| bridge.status(&s.id))).await;
        let now = now_ms();
        let live = self.live();
        let blank = Runtime::default();
        screens
            .into_iter()
            .zip(statuses)
            .map(|(screen, status)| {
                let id = format!("{BRIDGE_PREFIX}{}", screen.id);
                let runtime = live.runtime.get(&id).unwrap_or(&blank);
                let answered = status.is_ok() && !down;
                let (state, showing) = bridge_state(runtime, &status.unwrap_or_default(), now);
                let problem =
                    if answered { runtime.problem.as_deref() } else { Some("The TV bridge isn't answering.") };
                DisplayView {
                    detail: detail(state, showing.as_ref(), true, problem),
                    id,
                    name: screen.name,
                    can_power: true,
                    can_edit: false,
                    state,
                    showing,
                }
            })
            .collect()
    }

    /// Put an item on a display. Returns once the display has been told, not
    /// once it is showing: the list says when that is confirmed.
    pub async fn show(self: &Arc<Self>, id: &str, item: Item, title: String) -> Result<(), ApiError> {
        let current = Current {
            cmd: hex::encode(random_bytes::<6>()),
            ticket: hex::encode(random_bytes::<32>()),
            item,
            title,
            since: now_ms(),
        };
        if let Some(name) = id.strip_prefix(BRIDGE_PREFIX) {
            return self.show_on_bridge(id, name, current).await;
        }
        let name = {
            let guard = self.paired().await.map_err(|e| ApiError::new(500, e))?;
            guard.iter().flatten().find(|p| p.id == id).map(|p| p.name.clone())
        }
        .ok_or_else(|| ApiError::new(404, NO_DISPLAY))?;
        let mut live = self.live();
        let runtime = live.runtime.entry(id.to_string()).or_default();
        if !alive(&runtime.beat, current.since) {
            return Err(ApiError::new(409, format!("{name} isn't connected. Open {} on it first.", self.add_url)));
        }
        if runtime.beat.secure && matches!(&current.item, Item::Link { url } if url.starts_with("http://")) {
            return Err(ApiError::new(409, format!("{name} can only open https:// pages.")));
        }
        runtime.current = Some(current);
        Ok(())
    }

    async fn show_on_bridge(self: &Arc<Self>, id: &str, name: &str, current: Current) -> Result<(), ApiError> {
        let bridge = self.bridge.as_ref().ok_or_else(|| ApiError::new(404, NO_DISPLAY))?;
        let screens = bridge.screens().await.map_err(|e| ApiError::new(502, e))?;
        let screen = screens.into_iter().find(|s| s.id == name).ok_or_else(|| ApiError::new(404, NO_DISPLAY))?;
        if self.live().runtime.get(id).is_some_and(|r| r.turning_off) {
            return Err(ApiError::new(409, format!("{} is turning off. Try again in a moment.", screen.name)));
        }
        let url = match &current.item {
            Item::Link { url } => url.clone(),
            _ => format!("{}{}", screen.content_base, content_path(&current.ticket)),
        };
        let ticket = current.ticket.clone();
        // The ticket must work before the TV hears about it.
        {
            let mut live = self.live();
            let runtime = live.runtime.entry(id.to_string()).or_default();
            runtime.problem = None;
            runtime.current = Some(Current { cmd: String::new(), ..current });
        }
        let cmd = match bridge.show(name, &url).await {
            Ok(cmd) => cmd,
            Err(error) => {
                let mut live = self.live();
                if let Some(runtime) = live.runtime.get_mut(id) {
                    if runtime.current.as_ref().is_some_and(|c| c.ticket == ticket) {
                        runtime.current = None;
                    }
                }
                return Err(ApiError::new(502, error));
            }
        };
        let start_wake = {
            let mut live = self.live();
            let runtime = live.runtime.entry(id.to_string()).or_default();
            // A newer item may have been sent meanwhile; it keeps its place.
            if let Some(c) = runtime.current.as_mut().filter(|c| c.ticket == ticket) {
                c.cmd = cmd;
            }
            !std::mem::replace(&mut runtime.waking, true)
        };
        if start_wake {
            let (this, id, name) = (self.clone(), id.to_string(), name.to_string());
            tokio::spawn(async move {
                let result = this.wake_if_needed(&name).await;
                let mut live = this.live();
                let runtime = live.runtime.entry(id).or_default();
                runtime.waking = false;
                match result {
                    Ok(()) => runtime.woke_at = Some(now_ms()),
                    Err(error) => runtime.problem = Some(error.0),
                }
            });
        }
        Ok(())
    }

    async fn wake_if_needed(&self, name: &str) -> Res<()> {
        let bridge = self.bridge.as_ref().ok_or_else(|| Error::new(NO_DISPLAY))?;
        if bridge.status(name).await?.tv_alive {
            return Ok(());
        }
        bridge.wake(name).await
    }

    /// Clear a paired display; it goes back to its waiting screen.
    pub async fn stop(&self, id: &str) -> Result<(), ApiError> {
        if id.starts_with(BRIDGE_PREFIX) {
            return Err(ApiError::new(400, "turn this TV off instead"));
        }
        if !self.paired().await.map_err(|e| ApiError::new(500, e))?.iter().flatten().any(|p| p.id == id) {
            return Err(ApiError::new(404, NO_DISPLAY));
        }
        if let Some(runtime) = self.live().runtime.get_mut(id) {
            runtime.current = None;
        }
        Ok(())
    }

    /// Turn a bridge TV off, in the background: the bridge waits to see that it
    /// stays off. The bridge refuses when something else is on the screen, and
    /// the list then says so.
    pub async fn off(self: &Arc<Self>, id: &str) -> Result<(), ApiError> {
        let (Some(name), Some(bridge)) = (id.strip_prefix(BRIDGE_PREFIX), &self.bridge) else {
            return Err(ApiError::new(400, "Hive can't turn this display off"));
        };
        let screens = bridge.screens().await.map_err(|e| ApiError::new(502, e))?;
        if !screens.iter().any(|s| s.id == name) {
            return Err(ApiError::new(404, NO_DISPLAY));
        }
        {
            let mut live = self.live();
            let runtime = live.runtime.entry(id.to_string()).or_default();
            if std::mem::replace(&mut runtime.turning_off, true) {
                return Ok(());
            }
            runtime.problem = None;
        }
        let (this, id, name) = (self.clone(), id.to_string(), name.to_string());
        tokio::spawn(async move {
            let result = match &this.bridge {
                Some(bridge) => bridge.off(&name).await,
                None => Ok(()),
            };
            let mut live = this.live();
            let runtime = live.runtime.entry(id).or_default();
            runtime.turning_off = false;
            match result {
                Ok(()) => (runtime.current, runtime.woke_at) = (None, None),
                Err(error) => runtime.problem = Some(error.0),
            }
        });
        Ok(())
    }
}

const NO_DISPLAY: &str = "no such display";

impl Current {
    fn showing(&self) -> Showing {
        Showing { kind: self.item.kind(), title: self.title.clone(), since: Some(iso_ms(self.since)) }
    }
}

fn display_name(raw: &str) -> String {
    let name = clean_label(raw);
    // `clean_label` falls back to "Device".
    if raw.trim().is_empty() {
        "TV".into()
    } else {
        name
    }
}

fn alive(beat: &Beat, now: i64) -> bool {
    beat.at > 0 && now - beat.at < ALIVE_MS
}

fn web_state(runtime: &Runtime, now: i64) -> (DisplayState, Option<Showing>) {
    if !alive(&runtime.beat, now) {
        return (DisplayState::Offline, None);
    }
    let Some(current) = &runtime.current else { return (DisplayState::Ready, None) };
    let on_it = runtime.beat.cmd.as_deref() == Some(current.cmd.as_str());
    let confirmed = on_it && runtime.beat.ticked_at.is_some_and(|at| now - at < ALIVE_MS);
    (sent_state(current, on_it, confirmed, now), Some(current.showing()))
}

fn sent_state(current: &Current, on_it: bool, confirmed: bool, now: i64) -> DisplayState {
    if confirmed {
        DisplayState::Displayed
    } else if on_it && matches!(current.item, Item::Link { .. }) {
        DisplayState::Unconfirmed
    } else if now - current.since < SENDING_MS {
        DisplayState::Sending
    } else {
        DisplayState::Unconfirmed
    }
}

fn bridge_state(runtime: &Runtime, status: &BridgeStatus, now: i64) -> (DisplayState, Option<Showing>) {
    if runtime.turning_off {
        return (DisplayState::TurningOff, None);
    }
    let not_ours = match status.power.as_deref() {
        Some("on") => DisplayState::InUse,
        _ => DisplayState::Offline,
    };
    match &runtime.current {
        // `cmd` is empty while the bridge is being told.
        Some(current) if current.cmd.is_empty() || Some(&current.cmd) == status.cmd.as_ref() => {
            // The bridge answers once the receiver is told to open, a few seconds before it calls in.
            let opening = runtime.waking || runtime.woke_at.is_some_and(|at| now - at < OPENING_MS);
            if status.tv_alive || opening || current.cmd.is_empty() {
                let state = sent_state(current, status.receiver_on_cmd, status.confirmed, now);
                (state, Some(current.showing()))
            } else {
                (not_ours, None)
            }
        }
        _ if !status.tv_alive => (not_ours, None),
        _ if status.cmd.is_some() && status.receiver_on_cmd => {
            let state = if status.confirmed { DisplayState::Displayed } else { DisplayState::Unconfirmed };
            (state, Some(Showing { kind: ShowingKind::Other, title: "Sent from outside Hive".into(), since: None }))
        }
        _ => (DisplayState::Ready, None),
    }
}

/// The state in plain words, the same in every app.
fn detail(state: DisplayState, showing: Option<&Showing>, power: bool, problem: Option<&str>) -> String {
    let title = showing.map_or("", |s| s.title.as_str());
    let text = match state {
        DisplayState::Offline if power => "Off".to_string(),
        DisplayState::Offline => "Not connected".to_string(),
        DisplayState::InUse => "On, showing something else".to_string(),
        DisplayState::Ready => "Ready".to_string(),
        DisplayState::Sending => format!("Sending {title}…"),
        DisplayState::Displayed => format!("Displayed: {title}"),
        DisplayState::Unconfirmed => format!("Unconfirmed: {title} was sent, but can't report back"),
        DisplayState::TurningOff => "Turning off…".to_string(),
    };
    match problem {
        Some(problem) => format!("{text}. {problem}"),
        None => text,
    }
}

#[cfg(test)]
mod anti_starvation_tests {
    use super::*;

    #[test]
    fn scoped_start_caps_per_client_without_evicting_other_displays() {
        let tmp = std::env::temp_dir().join(format!("hive-displays-test-{}.json", Uuid::new_v4()));
        let displays = Displays::new(tmp, "https://hive.example".to_string(), None);

        let (_legit_tok, legit_code) = displays.try_start_for_client("198.51.100.10").unwrap();
        let (_t1, _c1) = displays.try_start_for_client("203.0.113.5").unwrap();
        let (_t2, _c2) = displays.try_start_for_client("203.0.113.5").unwrap();

        let err = displays.try_start_for_client("203.0.113.5").unwrap_err();
        assert_eq!(err.status, 429);

        // Legitimate client's pending code remains intact and un-evicted.
        let live = displays.live();
        assert!(live.pending.values().any(|p| p.code == legit_code));
    }

    #[test]
    fn scoped_start_rejects_with_429_at_global_cap_instead_of_evicting_existing_codes() {
        let tmp = std::env::temp_dir().join(format!("hive-displays-cap-{}.json", Uuid::new_v4()));
        let displays = Displays::new(tmp, "https://hive.example".to_string(), None);

        let (_first_tok, first_code) = displays.try_start_for_client("client-0").unwrap();
        for i in 1..MAX_PENDING {
            displays.try_start_for_client(&format!("client-{i}")).unwrap();
        }

        let err = displays.try_start_for_client("client-overflow").unwrap_err();
        assert_eq!(err.status, 429);

        let live = displays.live();
        assert_eq!(live.pending.len(), MAX_PENDING);
        assert!(live.pending.values().any(|p| p.code == first_code));
    }
}
