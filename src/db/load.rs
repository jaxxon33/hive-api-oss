//! Turning relay rows into the domain types (`triage-server.ts`,
//! `channels.ts`, `identity-labels.ts`, `dm-label.ts`).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sql::{THREAD_CONTENT_CHARS, THREAD_EVENT_LIMIT};
use super::{FactsCache, RelayData, TriageRows};
use crate::agents::{agent_pubkey_flags, agent_pubkey_labels};
use crate::config::Config;
use crate::error::Res;
use crate::hex_id::is_hex64;
use crate::jstime::iso_ms;
use crate::triage::cards::{annotate_thread, ParsedChoices, ThreadItem};
use crate::triage::derive::{build_triage, derive_status};
use crate::triage::model::{AskKind, EmptyChannel, OpenAsk, ReportKind, ThreadFacts, TriagePayload, TriageStatus};
use crate::triage::store::{js_string, ThreadVersion};
use crate::triage::store_io::read_triage_store;
use crate::triage::text::{report_kind_of, search_snippet, triage_snippet};

/// Labels by lowercase hex pubkey.
pub type Labels = BTreeMap<String, String>;

fn hex_or(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or("").to_lowercase()
}

fn iso_or_null(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn first8(value: &str) -> String {
    value.chars().take(8).collect()
}

fn first12(value: &str) -> String {
    value.chars().take(12).collect()
}

/// Label a DM by its other participants, never by the generic stored name.
pub fn dm_label(peers: &[(String, String)], owner_pubkey: &str, channel_id: &str) -> String {
    let owner = owner_pubkey.to_lowercase();
    let names: Vec<String> = peers
        .iter()
        .filter(|(pubkey, _)| pubkey.to_lowercase() != owner)
        .map(|(pubkey, label)| {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                first12(pubkey)
            } else {
                trimmed.to_string()
            }
        })
        .collect();
    let joined = names.join(", ");
    if joined.is_empty() {
        format!("DM {}", first8(channel_id))
    } else {
        joined
    }
}

/// Labels from kind-0 profiles: `display_name` then `name`, 1-40 characters,
/// no newlines or `=`. Malformed profiles are ignored.
pub fn parse_profile_labels(rows: &[(String, String)]) -> Labels {
    let mut labels = Labels::new();
    for (pubkey, content) in rows {
        let pubkey = pubkey.trim().to_lowercase();
        if !is_hex64(&pubkey) {
            continue;
        }
        let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(content) else {
            continue;
        };
        let truthy = |key: &str| {
            parsed.get(key).filter(|v| match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::String(s) => !s.is_empty(),
                Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                _ => true,
            })
        };
        let name = js_string(truthy("display_name").or_else(|| truthy("name")));
        let name = name.trim();
        let length = name.encode_utf16().count();
        if !(1..=40).contains(&length) || name.contains(['\n', '\r', '=']) {
            continue;
        }
        labels.insert(pubkey, name.to_string());
    }
    labels
}

/// Resolve labels consistently everywhere identities are rendered. Nostr
/// profiles cover remote agents; the owner and local agent configuration
/// remain authoritative when labels overlap.
pub async fn identity_labels(relay: &dyn RelayData, config: &Config) -> Res<Labels> {
    let mut labels = parse_profile_labels(&relay.profile_rows().await?);
    labels.insert(config.owner_pubkey.clone(), config.owner_label.clone());
    labels.extend(agent_pubkey_labels(config).await);
    Ok(labels)
}

fn open_ask_of(row: &Value) -> Option<OpenAsk> {
    let id = hex_or(row.get("askId"));
    let at = iso_or_null(row.get("askAt"))?;
    let kind = match report_kind_of(row.get("askTail").and_then(Value::as_str)) {
        Some(ReportKind::Question) => AskKind::Question,
        Some(ReportKind::Review) => AskKind::Review,
        _ => return None,
    };
    if id.is_empty() {
        return None;
    }
    Some(OpenAsk { id, at, kind })
}

/// Parse the thread-facts rows.
pub fn facts_from_rows(rows: &[String], labels: &Labels, owner_pubkey: &str) -> Vec<ThreadFacts> {
    let mut facts = Vec::new();
    for line in rows {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let root_id = hex_or(row.get("rootId"));
        let last_id = hex_or(row.get("lastId"));
        let channel_id = row.get("channelId").and_then(Value::as_str).unwrap_or("").to_string();
        if root_id.is_empty() || last_id.is_empty() || channel_id.is_empty() {
            continue;
        }
        let mention_last_id = Some(hex_or(row.get("mentionLastId"))).filter(|id| !id.is_empty());
        let channel_type = row.get("channelType").and_then(Value::as_str).unwrap_or("stream").to_string();
        // DMs share the stored name "DM"; label them by who else is in them.
        let channel_name = if channel_type == "dm" {
            let peers: Vec<(String, String)> = row
                .get("peers")
                .and_then(Value::as_array)
                .map(|keys| {
                    keys.iter()
                        .map(|key| hex_or(Some(key)))
                        .filter(|key| is_hex64(key))
                        .map(|key| {
                            let label = labels.get(&key).cloned().unwrap_or_else(|| first12(&key));
                            (key, label)
                        })
                        .collect()
                })
                .unwrap_or_default();
            dm_label(&peers, owner_pubkey, &channel_id)
        } else {
            match row.get("channelName").and_then(Value::as_str) {
                Some(name) => name.to_string(),
                None => first8(&channel_id),
            }
        };
        let assignees = row
            .get("assignees")
            .and_then(Value::as_array)
            .map(|keys| {
                keys.iter().filter_map(Value::as_str).filter(|key| is_hex64(key)).map(str::to_lowercase).collect()
            })
            .unwrap_or_default();
        facts.push(ThreadFacts {
            root_id,
            channel_id,
            channel_name,
            channel_type,
            root_at: js_string(row.get("rootAt")),
            root_pubkey: hex_or(row.get("rootPubkey")),
            root_snippet: triage_snippet(row.get("rootContent").and_then(Value::as_str), 280),
            last_id,
            last_at: js_string(row.get("lastAt")),
            last_pubkey: hex_or(row.get("lastPubkey")),
            last_snippet: triage_snippet(row.get("lastContent").and_then(Value::as_str), 280),
            owner_last_at: iso_or_null(row.get("ownerLastAt")),
            mention_last_at: mention_last_id.as_ref().and_then(|_| iso_or_null(row.get("mentionLastAt"))),
            report_kind: mention_last_id
                .as_ref()
                .and_then(|_| report_kind_of(row.get("mentionTail").and_then(Value::as_str))),
            mention_last_id,
            open_ask: open_ask_of(&row),
            assignees,
            assignee_done_at: iso_or_null(row.get("assigneeDoneAt")),
            count: row.get("count").and_then(Value::as_i64).unwrap_or_default(),
            workflow_root: row.get("workflowRoot").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    facts
}

/// Parse the empty-project candidate rows.
pub fn empty_channels_from_rows(rows: &[String]) -> Vec<EmptyChannel> {
    rows.iter()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter_map(|row| {
            let channel_id = row.get("channelId")?.as_str()?.to_string();
            let created_at = iso_or_null(row.get("createdAt"))?;
            Some(EmptyChannel {
                channel_name: match row.get("channelName").and_then(Value::as_str) {
                    Some(name) => name.to_string(),
                    None => first8(&channel_id),
                },
                channel_type: row.get("channelType").and_then(Value::as_str).unwrap_or("stream").to_string(),
                channel_id,
                created_at,
            })
        })
        .collect()
}

async fn assemble_triage(
    relay: &dyn RelayData,
    config: &Config,
    now: i64,
    rows: TriageRows,
    facts_read_at: i64,
) -> Res<TriagePayload> {
    let store_path = config.triage_store_path();
    let (store, labels) = tokio::join!(read_triage_store(&store_path), identity_labels(relay, config));
    let (store, labels) = (store?, labels?);
    let facts = facts_from_rows(&rows.facts, &labels, &config.owner_pubkey);
    let empty = empty_channels_from_rows(&rows.empty_channels);
    let mut payload = build_triage(&facts, &empty, &store.marks, &labels, now, store.revision);
    // When the rows were read, not when this request assembled marks and labels.
    payload.generated_at = iso_ms(facts_read_at);
    Ok(payload)
}

/// Load the full triage payload. Every call reads the relay.
pub async fn load_triage(relay: &dyn RelayData, config: &Config, now: i64) -> Res<TriagePayload> {
    let rows = relay.triage_rows().await?;
    assemble_triage(relay, config, now, rows, now).await
}

/// GET /api/triage and the push worker. Relay rows are shared for a few
/// seconds, unless a change has been seen since they were read (`since`, from
/// [`crate::changes::ChangeService::data_since`]); the store, labels and the
/// caller's `now` (settle, snooze, waiting) stay per request.
pub async fn load_triage_cached(
    relay: &dyn RelayData,
    config: &Config,
    now: i64,
    cache: &FactsCache<TriageRows>,
    since: i64,
) -> Res<TriagePayload> {
    let hit = cache.get_since(since, crate::jstime::now_ms, || relay.triage_rows()).await?;
    assemble_triage(relay, config, now, hit.value, hit.read_at_ms).await
}

/// A thread's triage status without the rest of the triage payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootStatus {
    /// Derived status, as `GET /api/triage` reports it.
    pub status: TriageStatus,
    /// When the owner last settled the thread. Kept when newer activity has
    /// reopened it, as in `GET /api/triage`.
    pub settled_at: Option<String>,
}

/// Triage status of the wanted threads, given as root id → channel id.
///
/// Uses the same relay rows, marks and [`derive_status`] as
/// [`load_triage_cached`], but settled threads are reported however old they
/// are. A root is absent when triage does not track it in that channel: the
/// channel is archived, or the owner cannot read it.
pub async fn load_root_statuses(
    relay: &dyn RelayData,
    config: &Config,
    now: i64,
    cache: &FactsCache<TriageRows>,
    since: i64,
    wanted: &BTreeMap<String, String>,
) -> Res<BTreeMap<String, RootStatus>> {
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let hit = cache.get_since(since, crate::jstime::now_ms, || relay.triage_rows()).await?;
    let marks = read_triage_store(&config.triage_store_path()).await?.marks;
    // Labels only name people and channels; the status does not use them.
    let facts = facts_from_rows(&hit.value.facts, &Labels::new(), &config.owner_pubkey);
    Ok(facts
        .iter()
        // A reply posted in another channel can name this root, which gives the
        // root a second row there. Only the root's own channel counts.
        .filter(|fact| wanted.get(&fact.root_id) == Some(&fact.channel_id))
        .map(|fact| {
            let settle = marks.settled.get(&fact.root_id);
            let snooze = marks.snoozed.get(&fact.root_id);
            let follow_up = marks.follow_ups.get(&fact.root_id);
            let status = derive_status(fact, settle, snooze, now, follow_up).status;
            (fact.root_id.clone(), RootStatus { status, settled_at: settle.map(|mark| mark.at.clone()) })
        })
        .collect())
}

/// The relay's view of each requested thread version, for binding and
/// accepting suggestions.
pub async fn load_thread_versions(relay: &dyn RelayData, roots: &[String]) -> Res<BTreeMap<String, ThreadVersion>> {
    let mut unique: Vec<String> = Vec::new();
    for root in roots {
        let root = crate::hex_id::assert_hex64(root, "root id")?;
        if !unique.contains(&root) {
            unique.push(root);
        }
    }
    let mut versions = BTreeMap::new();
    if unique.is_empty() {
        return Ok(versions);
    }
    for line in relay.thread_version_rows(&unique).await? {
        let Ok(row) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let root = hex_or(row.get("root"));
        let last_id = hex_or(row.get("lastId"));
        let Some(last_at) = iso_or_null(row.get("lastAt")) else {
            continue;
        };
        if root.is_empty() || last_id.is_empty() {
            continue;
        }
        let n = row.get("n").and_then(Value::as_i64).unwrap_or_default();
        versions.insert(
            root,
            ThreadVersion {
                last_id,
                last_at,
                complete: n <= THREAD_EVENT_LIMIT && row.get("clipped").and_then(Value::as_bool) != Some(true),
            },
        );
    }
    Ok(versions)
}

/// One event of a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ThreadEvent {
    /// Event id.
    pub id: String,
    /// Author.
    pub pubkey: String,
    /// The signed reply's parent, resolved by the relay on ingest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Author label.
    pub label: String,
    /// Event time.
    pub created_at: String,
    /// Content, cut at the content limit.
    pub content: String,
    /// The event p-tags the owner.
    pub mentions_owner: bool,
    /// The content was cut.
    pub clipped: bool,
    /// Image URLs from the event's `imeta` tags (new in hive-api; omitted when
    /// there are none, so image-free threads match buzz-ui exactly).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// Parsed `Choices:` questions on this event, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<ParsedChoices>,
}

/// Image URLs from raw `imeta` tags: entries `url <URL>` whose `m` entry is an
/// image type, or that have no `m` entry and an image file extension.
pub fn imeta_images(imeta: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(tags)) = imeta else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for tag in tags {
        let Value::Array(parts) = tag else { continue };
        let entries: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
        let field = |name: &str| {
            entries.iter().find_map(|entry| entry.strip_prefix(name).and_then(|rest| rest.strip_prefix(' ')))
        };
        let Some(url) = field("url").map(str::trim).filter(|url| url.starts_with("https://")) else { continue };
        let is_image = match field("m") {
            Some(mime) => mime.trim().starts_with("image/"),
            None => {
                let ext = url.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                crate::media::content_type_for_ext(&ext).is_some()
            }
        };
        if is_image && !images.iter().any(|seen| seen == url) {
            images.push(url.to_string());
        }
    }
    images
}

/// `GET /api/triage/thread` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ThreadRead {
    /// Configured owner identity for decision readback.
    #[serde(rename = "ownerPubkey")]
    pub owner_pubkey: String,
    /// Events, oldest first (the newest [`THREAD_EVENT_LIMIT`], or a window
    /// around `focus` when that event is older).
    pub events: Vec<ThreadEvent>,
    /// Kind-9 events in the thread.
    pub total: i64,
    /// Anything missing or clipped.
    pub truncated: bool,
    /// The window is centered on a message older than the newest page.
    /// Omitted when false so older clients keep the previous JSON shape.
    #[serde(skip_serializing_if = "is_false")]
    pub anchored: bool,
    /// Events grouped into standalone messages and agent progress cards.
    pub items: Vec<ThreadItem>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One search hit. `root_id` is the thread to open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    /// Matching event.
    pub event_id: String,
    /// Thread root. The same as `event_id` when the match is the root.
    pub root_id: String,
    /// Channel the message belongs to.
    pub channel_id: String,
    /// Channel name.
    pub channel_name: String,
    /// Author label.
    pub label: String,
    /// Event time.
    pub created_at: String,
    /// Shortened message text.
    pub snippet: String,
}

/// The events of one thread, for previews and the beekeeper.
/// `focus` asks for that event even when it is older than the newest page.
pub async fn load_thread_events(
    relay: &dyn RelayData,
    config: &Config,
    root: &str,
    focus: Option<&str>,
) -> Res<ThreadRead> {
    let root = crate::hex_id::assert_hex64(root, "root id")?;
    let focus = match focus {
        Some(focus) if !focus.trim().is_empty() => Some(crate::hex_id::assert_hex64(focus, "focus id")?),
        _ => None,
    };
    let root = root.as_str();
    let rows = match &focus {
        Some(focus) => relay.thread_focus_rows(root, focus).await?,
        None => relay.thread_event_rows(root).await?,
    };
    let labels = identity_labels(relay, config).await?;
    let mut events = Vec::new();
    let mut total = 0;
    let mut anchored = false;
    for line in rows {
        let Ok(row) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = hex_or(row.get("id"));
        let pubkey = hex_or(row.get("pubkey"));
        total = total.max(row.get("total").and_then(Value::as_i64).unwrap_or_default());
        anchored = anchored || row.get("anchored").and_then(Value::as_bool) == Some(true);
        if id.is_empty() || pubkey.is_empty() {
            continue;
        }
        events.push(ThreadEvent {
            label: labels.get(&pubkey).cloned().unwrap_or_else(|| first12(&pubkey)),
            id,
            pubkey,
            reply_to: row.get("replyTo").and_then(Value::as_str).filter(|id| is_hex64(id)).map(str::to_owned),
            created_at: js_string(row.get("createdAt")),
            content: row.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
            mentions_owner: row.get("mentionsOwner").and_then(Value::as_bool) == Some(true),
            clipped: row.get("clipped").and_then(Value::as_bool) == Some(true),
            images: imeta_images(row.get("imeta")),
            choices: None,
        });
    }
    let truncated = total > events.len() as i64 || events.iter().any(|event| event.clipped);
    let items = annotate_thread(&mut events, &config.owner_pubkey);
    Ok(ThreadRead { owner_pubkey: config.owner_pubkey.clone(), events, total, truncated, anchored, items })
}

/// Messages matching `query` in channels the owner can read.
/// `root` limits the match to one thread. Fewer than two characters matches nothing.
pub async fn search_messages(
    relay: &dyn RelayData,
    config: &Config,
    query: &str,
    root: Option<&str>,
) -> Res<Vec<SearchHit>> {
    let query = query.trim();
    if query.chars().count() < 2 {
        return Ok(Vec::new());
    }
    if let Some(root) = root {
        crate::hex_id::assert_hex64(root, "root id")?;
    }
    let (rows, labels) = tokio::join!(relay.search_rows(query, root), identity_labels(relay, config));
    let (rows, labels) = (rows?, labels?);
    let mut items = Vec::new();
    for line in rows {
        let Ok(row) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let event_id = hex_or(row.get("eventId"));
        let root_id = hex_or(row.get("rootId"));
        let pubkey = hex_or(row.get("pubkey"));
        let channel_id = row.get("channelId").and_then(Value::as_str).unwrap_or("").to_string();
        if event_id.is_empty() || root_id.is_empty() || channel_id.is_empty() {
            continue;
        }
        items.push(SearchHit {
            label: labels.get(&pubkey).cloned().unwrap_or_else(|| first12(&pubkey)),
            event_id,
            root_id,
            channel_id,
            channel_name: row.get("channelName").and_then(Value::as_str).unwrap_or("").to_string(),
            created_at: js_string(row.get("createdAt")),
            snippet: {
                let clipped = row.get("clipped").and_then(Value::as_bool) == Some(true);
                let mut snippet = search_snippet(row.get("content").and_then(Value::as_str), query, 200);
                if clipped && snippet != "(attachment)" {
                    if !snippet.starts_with('\u{2026}') {
                        snippet.insert(0, '\u{2026}');
                    }
                    if !snippet.ends_with('\u{2026}') {
                        snippet.push('\u{2026}');
                    }
                }
                snippet
            },
        });
    }
    Ok(items)
}

/// One channel member (`ChannelMember` in buzz-ui).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMember {
    /// Member pubkey.
    pub pubkey: String,
    /// Role.
    pub role: String,
    /// Display label, when known.
    pub label: Option<String>,
    /// When they joined (Postgres text form).
    pub joined_at: Option<String>,
}

/// Active members of a channel, owners first.
pub async fn list_channel_members(relay: &dyn RelayData, config: &Config, channel_id: &str) -> Res<Vec<ChannelMember>> {
    let channel_id = crate::hex_id::assert_uuid(channel_id)?;
    let channel_id = channel_id.as_str();
    let (rows, labels) = tokio::join!(relay.member_rows(channel_id), identity_labels(relay, config));
    let (rows, labels) = (rows?, labels?);
    Ok(rows
        .into_iter()
        .map(|(pubkey, role, joined_at)| {
            let pubkey = pubkey.to_lowercase();
            ChannelMember {
                label: labels.get(&pubkey).cloned(),
                pubkey,
                role,
                joined_at: joined_at.filter(|s| !s.is_empty()),
            }
        })
        .collect())
}

/// Latest-event cap, re-exported for the routes.
pub const CONTENT_CHARS: i64 = THREAD_CONTENT_CHARS;

/// A channel's canvas: `{content, updatedAt}` (both null when none was set).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelCanvas {
    /// Latest canvas text.
    pub content: Option<String>,
    /// When it was written.
    pub updated_at: Option<String>,
}

/// The latest canvas of a channel the owner can read. `None` when the channel
/// does not exist, was deleted, or the owner cannot read it (the route answers
/// 404 for all three, so a private channel's existence does not leak).
pub async fn load_channel_canvas(relay: &dyn RelayData, channel_id: &str) -> Res<Option<ChannelCanvas>> {
    let channel_id = crate::hex_id::assert_uuid(channel_id)?;
    let Some(line) = relay.canvas_row(&channel_id).await? else {
        return Ok(None);
    };
    let row: Value = serde_json::from_str(line.trim())?;
    if row.get("readable").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    Ok(Some(ChannelCanvas {
        content: row.get("content").and_then(Value::as_str).map(str::to_string),
        updated_at: iso_or_null(row.get("updatedAt")),
    }))
}

/// One active reaction in a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionItem {
    /// The message reacted to.
    pub event_id: String,
    /// Who reacted.
    pub pubkey: String,
    /// The emoji (`+` for an empty kind-7 content).
    pub emoji: String,
    /// The kind-7 event itself, when the relay recorded it: the id a kind-5
    /// deletion must name to remove the reaction.
    pub reaction_event_id: Option<String>,
}

/// `GET /api/reactions?root=`: `{items, truncated}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadReactions {
    /// Reactions, oldest first.
    pub items: Vec<ReactionItem>,
    /// More than [`super::sql::THREAD_REACTION_LIMIT`] matched.
    pub truncated: bool,
}

/// Active reactions on one thread's messages, in channels the owner can read.
pub async fn load_thread_reactions(relay: &dyn RelayData, root: &str) -> Res<ThreadReactions> {
    let root = crate::hex_id::assert_hex64(root, "root id")?;
    let limit = super::sql::THREAD_REACTION_LIMIT;
    let rows = relay.reaction_rows(&root, limit + 1).await?;
    let mut items = Vec::new();
    for line in &rows {
        let Ok(row) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let event_id = hex_or(row.get("eventId"));
        let pubkey = hex_or(row.get("pubkey"));
        let emoji = row.get("emoji").and_then(Value::as_str).unwrap_or("").to_string();
        if !is_hex64(&event_id) || !is_hex64(&pubkey) || emoji.is_empty() {
            continue;
        }
        let reaction_event_id = Some(hex_or(row.get("reactionEventId"))).filter(|id| is_hex64(id));
        items.push(ReactionItem { event_id, pubkey, emoji, reaction_event_id });
    }
    let truncated = rows.len() as i64 > limit;
    items.truncate(limit as usize);
    Ok(ThreadReactions { items, truncated })
}

/// A relay member the owner can DM or add to a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    /// Pubkey.
    pub pubkey: String,
    /// Relay role (`owner`, `admin`, `member`).
    pub role: String,
    /// Display label, when known.
    pub label: Option<String>,
    /// A local agent (new memberships should use the `bot` role).
    pub is_agent: bool,
}

/// Relay members except the owner and archived local agents.
pub async fn list_people(relay: &dyn RelayData, config: &Config) -> Res<Vec<Person>> {
    let (rows, labels, agents) =
        tokio::join!(relay.relay_member_rows(), identity_labels(relay, config), agent_pubkey_flags(config));
    let (rows, labels) = (rows?, labels?);
    let owner = config.owner_pubkey.to_lowercase();
    let mut people = Vec::new();
    for line in &rows {
        let Ok(row) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let pubkey = hex_or(row.get("pubkey"));
        if !is_hex64(&pubkey) || pubkey == owner {
            continue;
        }
        let archived = agents.get(&pubkey).copied();
        if archived == Some(true) {
            continue;
        }
        people.push(Person {
            label: labels.get(&pubkey).cloned(),
            role: row.get("role").and_then(Value::as_str).unwrap_or("member").to_string(),
            is_agent: archived.is_some(),
            pubkey,
        });
    }
    Ok(people)
}

/// The full DM member set for `others` (1–8 distinct pubkeys, owner
/// excluded): the owner first, then them, lowercased. Errors are input errors.
pub fn dm_participants(config: &Config, others: &[String]) -> Res<Vec<String>> {
    if others.is_empty() || others.len() > 8 {
        return Err(crate::error::Error::new("participants must list 1 to 8 other pubkeys"));
    }
    let owner = config.owner_pubkey.to_lowercase();
    let mut all = vec![owner.clone()];
    for raw in others {
        let pubkey = crate::hex_id::assert_hex_pubkey(raw)?;
        if pubkey == owner {
            return Err(crate::error::Error::new("do not include the owner in participants"));
        }
        if all.contains(&pubkey) {
            return Err(crate::error::Error::new("duplicate participant"));
        }
        all.push(pubkey);
    }
    Ok(all)
}

/// The relay's DM participant hash: SHA-256 over the sorted, deduplicated
/// raw 32-byte pubkeys (`compute_participant_hash` in buzz-db).
pub fn dm_participant_hash(participants: &[String]) -> Res<String> {
    use sha2::{Digest, Sha256};
    let mut keys = participants
        .iter()
        .map(|p| crate::hex_id::assert_hex_pubkey(p).and_then(|hex| hex::decode(hex).map_err(|e| e.to_string().into())))
        .collect::<Res<Vec<Vec<u8>>>>()?;
    keys.sort_unstable();
    keys.dedup();
    let mut hasher = Sha256::new();
    for key in &keys {
        hasher.update(key);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `GET /api/dms`: the DM a kind-41010 for these participants would open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmLookup {
    /// The DM, when one exists.
    pub channel_id: Option<String>,
    /// The owner hid it; publishing the 41010 un-hides it.
    pub hidden: bool,
}

/// Look up the DM for `participants` (from [`dm_participants`]) the way the
/// relay's DM open does: by participant hash.
pub async fn find_dm(relay: &dyn RelayData, participants: &[String]) -> Res<DmLookup> {
    let hash = dm_participant_hash(participants)?;
    let Some(line) = relay.dm_row(&hash).await? else {
        return Ok(DmLookup { channel_id: None, hidden: false });
    };
    let row: Value = serde_json::from_str(line.trim())?;
    let channel_id = row.get("channelId").and_then(Value::as_str).map(crate::hex_id::assert_uuid).transpose()?;
    Ok(DmLookup {
        hidden: channel_id.is_some() && row.get("hidden").and_then(Value::as_bool) == Some(true),
        channel_id,
    })
}

/// One thread root and whether `caller` is a member of its channel and of the relay.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleAccess {
    /// Thread root event id.
    pub root_id: String,
    /// Channel the root lives in.
    pub channel_id: String,
    /// `stream`, `forum`, `dm`, or `workflow`.
    pub channel_type: String,
    /// `open` or a private visibility.
    pub visibility: String,
    /// Active channel membership (removed members are false).
    pub member: bool,
    /// Row in `relay_members`.
    pub relay_member: bool,
}

/// Channel facts for `roots`. Roots with no live event, or whose channel was
/// deleted, are absent. This does not apply the read rule; see
/// [`crate::title_access`].
pub async fn load_title_access(relay: &dyn RelayData, caller: &str, roots: &[String]) -> Res<Vec<TitleAccess>> {
    let mut out = Vec::new();
    for line in relay.title_access_rows(caller, roots).await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(serde_json::from_str(trimmed)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "7777777777777777777777777777777777777777777777777777777777777777";

    #[test]
    fn dm_hash_matches_the_relay_sorted_raw_key_digest() {
        // sha256(0x77*32 || 0xaa*32), the relay's compute_participant_hash; the
        // same rule matched all 22 production DMs (2026-11-03).
        let want = "84916127caa2a60084d1b77d89c2a755fd1d3f3116b840f7324f96f221d1732f";
        let agent = "AA".repeat(32);
        assert_eq!(dm_participant_hash(&[OWNER.to_string(), agent.clone()]).expect("hash"), want);
        assert_eq!(dm_participant_hash(&[agent.clone(), OWNER.to_string(), agent]).expect("hash"), want);
        assert!(dm_participant_hash(&["xyz".to_string()]).is_err());
    }

    #[test]
    fn profile_labels_prefer_display_name_and_normalize_pubkeys() {
        let pubkey = "5555555555555555555555555555555555555555555555555555555555555555";
        let rows = vec![(pubkey.to_uppercase(), r#"{"display_name":" CEO ","name":"fallback"}"#.to_string())];
        let labels = parse_profile_labels(&rows);
        assert_eq!(labels.get(pubkey).map(String::as_str), Some("CEO"));
        assert_eq!(labels.len(), 1);
    }

    #[test]
    fn profile_labels_fall_back_to_name() {
        let pubkey = "aa".repeat(32);
        let rows = vec![(pubkey.clone(), r#"{"name":"Remote agent"}"#.to_string())];
        assert_eq!(parse_profile_labels(&rows).get(&pubkey).map(String::as_str), Some("Remote agent"));
    }

    #[test]
    fn profile_labels_ignore_malformed_and_unsafe_profiles() {
        let rows = vec![
            ("bb".repeat(32), "{broken".to_string()),
            ("cc".repeat(32), r#"{"display_name":"bad\nname"}"#.to_string()),
            ("dd".repeat(32), format!(r#"{{"display_name":"{}"}}"#, "x".repeat(41))),
            ("not-a-pubkey".to_string(), r#"{"display_name":"Nope"}"#.to_string()),
        ];
        assert!(parse_profile_labels(&rows).is_empty());
    }

    #[test]
    fn dm_label_uses_peer_names_and_excludes_owner_any_case() {
        let owner = ("a".repeat(64), "Owner".to_string());
        let luna = ("b".repeat(64), "Luna".to_string());
        assert_eq!(dm_label(&[owner.clone(), luna.clone()], &"A".repeat(64), "12345678"), "Luna");
        let agent_a = ("c".repeat(64), "AgentA".to_string());
        assert_eq!(dm_label(&[owner.clone(), luna.clone(), agent_a], &owner.0, "12345678"), "Luna, AgentA");
        let blank = ("b".repeat(64), " ".to_string());
        assert_eq!(dm_label(&[owner.clone(), blank], &owner.0, "12345678"), "bbbbbbbbbbbb");
        assert_eq!(dm_label(std::slice::from_ref(&owner), &owner.0, "12345678-0000"), "DM 12345678");
    }

    #[test]
    fn facts_rows_parse_like_buzz_ui() {
        let row = serde_json::json!({
            "rootId": "AB".repeat(32), "channelId": "11111111-1111-4111-8111-111111111111",
            "channelName": "dev", "channelType": "stream", "peers": null,
            "rootAt": "2026-09-30T00:00:00+00:00", "rootPubkey": OWNER, "rootContent": "  hello\n world ",
            "lastId": "cd".repeat(32), "lastAt": "2026-09-30T00:10:00+00:00", "lastPubkey": "aa".repeat(32),
            "lastContent": "Done.\n\nStatus: done", "ownerLastAt": "2026-09-30T00:05:00+00:00",
            "mentionLastId": "cd".repeat(32), "mentionLastAt": "2026-09-30T00:10:00+00:00",
            "mentionTail": "Done.\n\nStatus: done", "askId": null, "askAt": null, "askTail": null,
            "assignees": ["AA".repeat(32), "nope"], "assigneeDoneAt": null, "count": 3
        });
        let facts = facts_from_rows(&[row.to_string()], &Labels::new(), OWNER);
        assert_eq!(facts.len(), 1);
        let f = &facts[0];
        assert_eq!(f.root_id, "ab".repeat(32));
        assert_eq!(f.root_snippet, "hello world");
        assert_eq!(f.report_kind, Some(ReportKind::Done));
        assert_eq!(f.assignees, vec!["aa".repeat(32)]);
        assert_eq!(f.open_ask, None);
        assert_eq!(f.count, 3);
        assert_eq!(f.owner_last_at.as_deref(), Some("2026-09-30T00:05:00+00:00"));
    }

    #[test]
    fn dm_threads_are_named_after_their_peers() {
        let row = serde_json::json!({
            "rootId": "01".repeat(32), "channelId": "22222222-2222-4222-8222-222222222222",
            "channelName": "DM", "channelType": "dm", "peers": [OWNER, "bb".repeat(32)],
            "rootAt": "2026-09-30T00:00:00+00:00", "rootPubkey": OWNER, "rootContent": "x",
            "lastId": "02".repeat(32), "lastAt": "2026-09-30T00:00:00+00:00", "lastPubkey": OWNER,
            "lastContent": "x", "count": 1
        });
        let mut labels = Labels::new();
        labels.insert("bb".repeat(32), "Luna".into());
        let facts = facts_from_rows(&[row.to_string()], &labels, OWNER);
        assert_eq!(facts[0].channel_name, "Luna");
    }
}

/// The newest run of a routine.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineRun {
    /// Relay run status (`completed`, `failed`, `running`, ...).
    pub status: String,
    /// `ok`, `waiting` (posted, no reply yet), `noReply`, `running`, `failed`,
    /// or `unknown` (e.g. the run's target agent can't be determined).
    pub result: String,
    /// When the run started (RFC 3339, ms, UTC).
    pub started_at: Option<String>,
    /// The relay's error text for a failed run.
    pub error: Option<String>,
    /// The message the run posted (the thread root agents reply under).
    pub message_id: Option<String>,
    /// Replies in that thread so far (from anyone).
    pub replies: Option<i64>,
    /// True when the routine's chosen agent has replied. Without a recorded
    /// agent (workflows not made by Hive) any reply counts.
    pub agent_replied: bool,
    /// The agent this run was sent to, from the step id of the definition the
    /// relay executed, when its full key is known (it replied, or it is still
    /// the routine's agent). Without that step id `result` is `unknown`.
    pub agent_pubkey: Option<String>,
}

/// One owner routine: a scheduled Buzz workflow (kind 30620).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Routine {
    /// Workflow id (the definition's `d` tag).
    pub id: String,
    /// Routine name.
    pub name: String,
    /// The pubkey that signed it (the owner or an owner alias).
    pub owner_pubkey: String,
    /// Project (channel) it posts in.
    pub channel_id: Option<String>,
    /// Project name.
    pub channel_name: Option<String>,
    /// The message each run posts (first step), e.g. `@Sol check ...`.
    pub text: Option<String>,
    /// UTC cron expression, when the schedule is a cron.
    pub cron: Option<String>,
    /// Interval such as `6h`, when the schedule is an interval.
    pub interval: Option<String>,
    /// The definition's description (Hive stores its local-time hint here).
    pub description: Option<String>,
    /// The agent this routine asks (`agent=<hex>` in a Hive description).
    pub agent_pubkey: Option<String>,
    /// True when the relay will fire it.
    pub enabled: bool,
    /// True for the one recipe shape Hive creates (one plain `send_message`
    /// step); other workflows are shown but only deletable.
    pub editable: bool,
    /// The current definition event id (`expected-revision` for an update).
    pub revision: Option<String>,
    /// Next fire time (RFC 3339 UTC), when it can be computed.
    pub next_run_at: Option<String>,
    /// When it was last changed.
    pub updated_at: Option<String>,
    /// The newest run, if any.
    pub last_run: Option<RoutineRun>,
}

/// A run that posted but got no reply within this window counts as `noReply`.
pub const ROUTINE_REPLY_GRACE_MS: i64 = 30 * 60 * 1000;

fn iso_from_pg(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).and_then(crate::jstime::parse_ms).map(iso_ms)
}

/// Parse `30s`/`15m`/`6h`/`1d` like the relay's `parse_duration_secs`.
pub fn interval_secs(text: &str) -> Option<i64> {
    let text = text.trim();
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = number.parse().ok()?;
    let per = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(per).filter(|s| *s > 0)
}

/// Next fire for the cron shapes Hive writes: `M H * * *` or `M H * * MON,WED`.
/// Day names only: the relay's cron parser counts numeric days from 1 = Sunday,
/// unlike classic cron, so numbers are ambiguous and return `None` (unknown).
pub fn next_cron_ms(expr: &str, now_ms: i64) -> Option<i64> {
    use chrono::{Datelike, Duration, TimeZone, Utc};
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 || f[2] != "*" || f[3] != "*" {
        return None;
    }
    let minute: u32 = f[0].parse().ok().filter(|m| *m < 60)?;
    let hour: u32 = f[1].parse().ok().filter(|h| *h < 24)?;
    let days: Option<Vec<u32>> = if f[4] == "*" {
        None
    } else {
        const NAMES: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
        let day = |d: &str| NAMES.iter().position(|n| n.eq_ignore_ascii_case(d)).map(|i| i as u32);
        Some(f[4].split(',').map(day).collect::<Option<Vec<_>>>()?)
    };
    let now = Utc.timestamp_millis_opt(now_ms).single()?;
    for ahead in 0..8 {
        let day = (now + Duration::days(ahead)).date_naive();
        let at = Utc.from_utc_datetime(&day.and_hms_opt(hour, minute, 0)?);
        let dow = at.weekday().num_days_from_sunday();
        if at > now && days.as_ref().is_none_or(|d| d.contains(&dow)) {
            return Some(at.timestamp_millis());
        }
    }
    None
}

/// Hive names a routine's one step `ask_<first 60 hex of the agent>` (step
/// ids are capped at 64 `[A-Za-z0-9_]` chars), so each run's trace records
/// which agent the executed definition targeted.
pub fn routine_step_agent_prefix(step_id: &str) -> Option<String> {
    let hex = step_id.strip_prefix("ask_")?.to_lowercase();
    (hex.len() == 60 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

/// The `agent=<hex>` field Hive writes in a routine description.
pub fn routine_agent(description: Option<&str>) -> Option<String> {
    let rest = description?.strip_prefix("hive-routine ")?;
    rest.split_whitespace()
        .find_map(|part| part.strip_prefix("agent="))
        .map(str::to_lowercase)
        .filter(|hex| is_hex64(hex))
}

fn routine_from_row(row: &Value, now_ms: i64) -> Option<Routine> {
    let def = row.get("definition")?;
    let description = def.get("description").and_then(Value::as_str).map(str::to_string);
    let agent = routine_agent(description.as_deref());
    let trigger = def.get("trigger")?;
    let steps = def.get("steps").and_then(Value::as_array).cloned().unwrap_or_default();
    let first = steps.first();
    let text = first.and_then(|s| s.get("text")).and_then(Value::as_str).map(str::to_string);
    let editable = steps.len() == 1
        && first.and_then(|s| s.get("action")).and_then(Value::as_str) == Some("send_message")
        && text.is_some()
        && first.is_some_and(|s| {
            ["if", "channel", "timeout_secs"].iter().all(|k| s.get(*k).is_none_or(Value::is_null))
                && s.get("reply_in_thread").and_then(Value::as_bool) != Some(true)
        });
    let cron = trigger.get("cron").and_then(Value::as_str).map(str::to_string);
    let interval = trigger.get("interval").and_then(Value::as_str).map(str::to_string);
    let enabled = row.get("enabled").and_then(Value::as_bool) == Some(true);
    let last_run = row.get("lastRun").filter(|v| v.is_object()).map(|run| {
        let status = run.get("status").and_then(Value::as_str).unwrap_or("").to_string();
        let started = run.get("startedAt").and_then(Value::as_str).and_then(crate::jstime::parse_ms);
        let replies = run.get("replies").and_then(Value::as_i64);
        let message_id = run.get("messageId").and_then(Value::as_str).filter(|s| is_hex64(s)).map(str::to_string);
        let authors: Vec<String> = run
            .get("replyAuthors")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_lowercase).collect())
            .unwrap_or_default();
        // Bind each run to the agent named in the step id of the definition
        // the relay actually executed (`ask_<60 hex>`), never to mentions in
        // the text (a task can name other people), today's agent, or timing.
        // Without that evidence a Hive routine's result is unknown.
        let prefix = run.get("stepId").and_then(Value::as_str).and_then(routine_step_agent_prefix);
        // The executed step id wins over today's description: removing `agent=`
        // later must not turn a person's reply into Answered. The any-reply
        // fallback is only for runs with no recorded target and no agent.
        let target_known = prefix.is_some() || agent.is_none();
        let agent_replied = match prefix.as_deref() {
            Some(prefix) => authors.iter().any(|a| a.starts_with(prefix)),
            None if agent.is_none() => replies.unwrap_or(0) > 0,
            None => false,
        };
        let run_agent = prefix
            .as_deref()
            .and_then(|prefix| authors.iter().chain(agent.iter()).find(|a| a.starts_with(prefix)).cloned());
        let result = match status.as_str() {
            "failed" | "cancelled" => "failed",
            "pending" | "running" | "waiting_approval" => "running",
            "completed" if !target_known => "unknown",
            "completed" if agent_replied => "ok",
            "completed" if started.is_some_and(|s| now_ms - s < ROUTINE_REPLY_GRACE_MS) => "waiting",
            "completed" => "noReply",
            _ => "unknown",
        };
        RoutineRun {
            result: result.to_string(),
            status,
            started_at: started.map(iso_ms),
            error: run.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
            message_id,
            replies,
            agent_replied,
            agent_pubkey: run_agent,
        }
    });
    let next_run_at = if !enabled {
        None
    } else if let Some(expr) = cron.as_deref() {
        next_cron_ms(expr, now_ms).map(iso_ms)
    } else if let Some(secs) = interval.as_deref().and_then(interval_secs) {
        // The relay fires once an interval has passed since the last fire.
        let base = last_run.as_ref().and_then(|r| r.started_at.as_deref()).and_then(crate::jstime::parse_ms);
        base.map(|b| b + secs * 1000).filter(|n| *n > now_ms).map(iso_ms)
    } else {
        None
    };
    Some(Routine {
        id: row.get("id").and_then(Value::as_str)?.to_string(),
        name: row.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
        owner_pubkey: hex_or(row.get("ownerPubkey")),
        channel_id: row.get("channelId").and_then(Value::as_str).map(str::to_string),
        channel_name: row.get("channelName").and_then(Value::as_str).map(str::to_string),
        text,
        cron,
        interval,
        description,
        agent_pubkey: agent,
        enabled,
        editable,
        revision: row.get("revision").and_then(Value::as_str).filter(|s| is_hex64(s)).map(str::to_string),
        next_run_at,
        updated_at: iso_from_pg(row.get("updatedAt")),
        last_run,
    })
}

/// Parse routine rows; malformed rows are skipped.
pub fn routines_from_rows(rows: &[String], now_ms: i64) -> Vec<Routine> {
    rows.iter()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter_map(|row| routine_from_row(&row, now_ms))
        .collect()
}

/// A routine id in canonical lowercase hyphenated form, or None.
pub fn canonical_uuid(id: &str) -> Option<String> {
    let parsed = uuid::Uuid::parse_str(id).ok()?;
    let text = parsed.hyphenated().to_string();
    (text == id).then_some(text)
}

/// The exact state of one routine id: `none` (never signed), `live`,
/// `deleted` (signed once, no longer runs) or `taken` (another key's workflow).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RoutineLookup {
    /// The routine id asked for.
    pub id: String,
    /// `none`, `live`, `deleted` or `taken`.
    pub state: &'static str,
}

/// The lookup state from one [`crate::db::sql::ROUTINE_LOOKUP`] row.
pub fn routine_lookup_from_row(id: &str, row: Option<&str>) -> RoutineLookup {
    let value = row.and_then(|line| serde_json::from_str::<Value>(line.trim()).ok()).unwrap_or(Value::Null);
    let flag = |name: &str| value.get(name).and_then(Value::as_bool).unwrap_or(false);
    let state = if flag("taken") {
        "taken"
    } else if flag("live") {
        "live"
    } else if flag("signed") {
        "deleted"
    } else {
        "none"
    };
    RoutineLookup { id: id.to_string(), state }
}

/// Looks up one routine id exactly.
pub async fn lookup_routine(relay: &dyn RelayData, id: &str) -> Res<RoutineLookup> {
    let row = relay.routine_lookup_row(id).await?;
    Ok(routine_lookup_from_row(id, row.as_deref()))
}

/// The owner's routines, newest first.
pub async fn list_routines(relay: &dyn RelayData, now_ms: i64) -> Res<Vec<Routine>> {
    Ok(routines_from_rows(&relay.routine_rows().await?, now_ms))
}

#[cfg(test)]
mod routine_tests {
    use super::{interval_secs, next_cron_ms};
    use crate::jstime::parse_ms;

    fn at(text: &str) -> i64 {
        parse_ms(text).unwrap()
    }

    #[test]
    fn cron_next_covers_daily_weekdays_and_rejects_other_shapes() {
        // Saturday 2026-11-21 04:00Z.
        let now = at("2026-11-21T04:00:00Z");
        assert_eq!(next_cron_ms("30 4 * * *", now), Some(at("2026-11-21T04:30:00Z")));
        assert_eq!(next_cron_ms("0 4 * * *", now), Some(at("2026-11-22T04:00:00Z")));
        // Weekdays only: next is Monday.
        assert_eq!(next_cron_ms("0 21 * * MON,TUE,WED,THU,FRI", now), Some(at("2026-11-23T21:00:00Z")));
        assert_eq!(next_cron_ms("0 1 * * sun", now), Some(at("2026-11-22T01:00:00Z")));
        // Numeric days are ambiguous (relay: 1 = Sunday), so unknown.
        for other in ["*/5 * * * *", "0 4 1 * *", "0 25 * * *", "0 4 * * 1", "0 4 * * MON-FRI", "0 4 * *"] {
            assert_eq!(next_cron_ms(other, now), None, "{other}");
        }
    }

    #[test]
    fn interval_units() {
        assert_eq!(interval_secs("15m"), Some(900));
        assert_eq!(interval_secs("6h"), Some(21_600));
        assert_eq!(interval_secs("1d"), Some(86_400));
        assert_eq!(interval_secs("0m"), None);
        assert_eq!(interval_secs("h"), None);
        assert_eq!(interval_secs("5w"), None);
    }
}
