//! Parsing and the pure state transitions of the triage store
//! (`triage-store.ts`). Validation is hand-written over `serde_json::Value` so
//! it accepts and rejects exactly what the TypeScript did, including the
//! legacy `pinned` marks that migrate to due follow-ups.

use std::collections::BTreeMap;

use chrono_tz::Tz;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::model::*;
use super::snooze::{melbourne, snooze_until};
use crate::error::{Error, Res};
use crate::hex_id::{assert_hex64, assert_uuid};
use crate::jstime::{iso_ms, parse_ms};

const MAX_ENTRIES: usize = 20_000;
/// Automatic retention ceiling for `settled` marks so `triage.json` never hits `MAX_ENTRIES`.
const SETTLED_PRUNE_KEEP: usize = 15_000;
const MAX_BATCH: usize = 2_000;
const MAX_SEEDS: usize = 500;
const MAX_PROPOSALS: usize = 5_000;
/// Automatic retention ceiling for `proposals` so incoming batches never hard-brick the store.
const PROPOSAL_PRUNE_KEEP: usize = 4_000;
/// Proposals per request from the beekeeper.
pub const MAX_PROPOSAL_BATCH: usize = 50;
const MAX_REASON_CHARS: usize = 600;
const MAX_EVIDENCE: usize = 5;
const MAX_EVIDENCE_CHARS: usize = 400;
const MAX_SEED_CHARS: usize = 2_000;
/// Follow-up and seed dates further out than this are rejected as typos.
const MAX_FUTURE_MS: i64 = 2 * 366 * 86_400_000;

/// `String(value ?? "")` for the value kinds that can appear in a request.
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(items)) => items.iter().map(|item| js_string(Some(item))).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn assert_iso(value: Option<&Value>, label: &str) -> Res<String> {
    match value {
        Some(Value::String(s)) if parse_ms(s).is_some() => Ok(s.clone()),
        _ => Err(Error::new(format!("{label} must be an ISO timestamp"))),
    }
}

fn record<'a>(raw: Option<&'a Value>, label: &str) -> Res<&'a Map<String, Value>> {
    match raw {
        Some(Value::Object(map)) if map.len() <= MAX_ENTRIES => Ok(map),
        _ => Err(Error::new(format!("Invalid {label}."))),
    }
}

fn parse_settle(raw: &Value) -> Res<SettleMark> {
    let data = record(Some(raw), "settle mark")?;
    Ok(SettleMark {
        up_to: assert_hex64(&js_string(data.get("upTo")), "upTo")?,
        up_to_at: assert_iso(data.get("upToAt"), "upToAt")?,
        at: assert_iso(data.get("at"), "at")?,
    })
}

fn parse_snooze(raw: &Value) -> Res<SnoozeMark> {
    let data = record(Some(raw), "snooze mark")?;
    let until = match data.get("until") {
        Some(Value::String(s)) if s == "pool" => "pool".to_string(),
        other => assert_iso(other, "until")?,
    };
    Ok(SnoozeMark { until, at: assert_iso(data.get("at"), "at")? })
}

fn parse_follow_up(raw: &Value) -> Res<FollowUpMark> {
    let data = record(Some(raw), "follow-up")?;
    Ok(FollowUpMark { due: assert_iso(data.get("due"), "due")?, at: assert_iso(data.get("at"), "at")? })
}

fn seed_text(value: Option<&Value>) -> Res<String> {
    let text = match value {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    };
    if text.is_empty() || text.encode_utf16().count() > MAX_SEED_CHARS {
        return Err(Error::new(format!("seed text must be 1-{MAX_SEED_CHARS} characters")));
    }
    Ok(text)
}

fn parse_seed(raw: &Value) -> Res<SeedMark> {
    let data = record(Some(raw), "seed")?;
    Ok(SeedMark {
        text: seed_text(data.get("text"))?,
        resurface_at: assert_iso(data.get("resurfaceAt"), "resurfaceAt")?,
        at: assert_iso(data.get("at"), "at")?,
    })
}

fn bounded_text(value: Option<&Value>, label: &str, max: usize, required: bool) -> Res<String> {
    let text = match value {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    };
    if (required && text.is_empty()) || text.encode_utf16().count() > max {
        return Err(Error::new(format!("{label} must be {}-{max} characters", u8::from(required))));
    }
    Ok(text)
}

fn parse_evidence(raw: Option<&Value>) -> Res<Vec<String>> {
    match raw {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= MAX_EVIDENCE => {
            items.iter().map(|item| bounded_text(Some(item), "evidence", MAX_EVIDENCE_CHARS, true)).collect()
        }
        _ => Err(Error::new(format!("evidence must be up to {MAX_EVIDENCE} items"))),
    }
}

fn parse_verdict(value: Option<&Value>) -> Res<ProposalVerdict> {
    match value.and_then(Value::as_str) {
        Some("settle") => Ok(ProposalVerdict::Settle),
        Some("keep") => Ok(ProposalVerdict::Keep),
        Some("uncertain") => Ok(ProposalVerdict::Uncertain),
        _ => Err(Error::new("verdict must be settle, keep or uncertain")),
    }
}

/// Server-side fields for a new proposal.
struct Stamp {
    id: String,
    by: String,
    at: String,
}

/// A stored or incoming proposal. A settle needs evidence, and a thread the
/// beekeeper could not read whole is never a settle (it becomes uncertain).
fn parse_proposal_mark(raw: &Value, stamp: Option<&Stamp>) -> Res<ProposalMark> {
    let data = record(Some(raw), "proposal")?;
    let Some(truncated) = data.get("truncated").and_then(Value::as_bool) else {
        return Err(Error::new("truncated must be true or false"));
    };
    let mut verdict = parse_verdict(data.get("verdict"))?;
    let evidence = parse_evidence(data.get("evidence"))?;
    if verdict == ProposalVerdict::Settle && truncated {
        verdict = ProposalVerdict::Uncertain;
    }
    if verdict == ProposalVerdict::Settle && evidence.is_empty() {
        return Err(Error::new("a settle suggestion needs evidence"));
    }
    let open_question = Some(bounded_text(data.get("openQuestion"), "openQuestion", MAX_REASON_CHARS, false)?)
        .filter(|q| !q.is_empty());
    if verdict == ProposalVerdict::Settle && open_question.is_some() {
        verdict = ProposalVerdict::Uncertain;
    }
    Ok(ProposalMark {
        id: match stamp {
            Some(s) => s.id.clone(),
            None => assert_uuid(&js_string(data.get("id")))?,
        },
        verdict,
        reason: bounded_text(data.get("reason"), "reason", MAX_REASON_CHARS, true)?,
        evidence,
        open_question,
        up_to: assert_hex64(&js_string(data.get("upTo")), "upTo")?,
        up_to_at: assert_iso(data.get("upToAt"), "upToAt")?,
        truncated,
        by: match stamp {
            Some(s) => s.by.clone(),
            None => bounded_text(data.get("by"), "by", 64, true)?,
        },
        at: match stamp {
            Some(s) => s.at.clone(),
            None => assert_iso(data.get("at"), "at")?,
        },
    })
}

/// One suggestion awaiting binding to relay facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalInput {
    /// Thread root.
    pub root_id: String,
    /// The validated mark.
    pub mark: ProposalMark,
}

/// What the server knows about a thread version, from the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadVersion {
    /// Latest event id.
    pub last_id: String,
    /// Its time.
    pub last_at: String,
    /// The reader can return the whole thread.
    pub complete: bool,
}

/// Validate a beekeeper POST body (`{ proposals: [...] }`).
pub fn parse_proposal_batch(raw: &Value, by: &str, now: i64) -> Res<Vec<ProposalInput>> {
    let body = record(Some(raw), "request")?;
    let items = match body.get("proposals") {
        Some(Value::Array(items)) if !items.is_empty() && items.len() <= MAX_PROPOSAL_BATCH => items,
        _ => return Err(Error::new(format!("proposals must be 1-{MAX_PROPOSAL_BATCH} items"))),
    };
    let at = iso_ms(now);
    items
        .iter()
        .map(|item| {
            let data = record(Some(item), "proposal")?;
            let root_id = assert_hex64(&js_string(data.get("rootId")), "root id")?;
            let stamp = Stamp { id: Uuid::new_v4().to_string(), by: by.to_string(), at: at.clone() };
            Ok(ProposalInput { root_id, mark: parse_proposal_mark(item, Some(&stamp))? })
        })
        .collect()
}

/// Bind a suggestion to what the relay says, not what the beekeeper claims:
/// refuse it unless `upTo` is the thread's latest event, take the timestamp
/// from the relay, and mark it truncated (so never a settle) when the reader
/// cannot return the whole thread.
pub fn bind_proposal(item: &ProposalInput, version: Option<&ThreadVersion>) -> Option<ProposalInput> {
    let version = version?;
    if version.last_id != item.mark.up_to {
        return None;
    }
    let truncated = item.mark.truncated || !version.complete;
    let mut mark = item.mark.clone();
    mark.up_to_at = version.last_at.clone();
    mark.truncated = truncated;
    if mark.verdict == ProposalVerdict::Settle && truncated {
        mark.verdict = ProposalVerdict::Uncertain;
    }
    Some(ProposalInput { root_id: item.root_id.clone(), mark })
}

fn parse_priority(value: &Value) -> Option<ChannelPriority> {
    match value.as_str() {
        Some("high") => Some(ChannelPriority::High),
        Some("normal") => Some(ChannelPriority::Normal),
        Some("low") => Some(ChannelPriority::Low),
        _ => None,
    }
}

/// Parse `triage.json`. Stores written before pins and seeds existed still
/// load, and retired pins become due follow-ups.
pub fn parse_triage_store(raw: &Value) -> Res<TriageStore> {
    let data = record(Some(raw), "triage store")?;
    let revision = data
        .get("revision")
        .and_then(Value::as_i64)
        .filter(|r| *r >= 0 && *r <= 9_007_199_254_740_991)
        .ok_or_else(|| Error::new("Invalid triage store."))?;
    let empty = Value::Object(Map::new());
    let section = |name: &str| record(Some(data.get(name).filter(|v| !v.is_null()).unwrap_or(&empty)), name);
    let mut marks = TriageMarks::default();
    for (id, mark) in section("settled")? {
        marks.settled.insert(assert_hex64(id, "root id")?, parse_settle(mark)?);
    }
    for (id, mark) in section("snoozed")? {
        marks.snoozed.insert(assert_hex64(id, "root id")?, parse_snooze(mark)?);
    }
    for (id, value) in section("priority")? {
        let priority = parse_priority(value).ok_or_else(|| Error::new("Invalid priority."))?;
        marks.priority.insert(assert_uuid(id)?, priority);
    }
    for (id, mark) in section("followUps")? {
        marks.follow_ups.insert(assert_hex64(id, "root id")?, parse_follow_up(mark)?);
    }
    // Retired pins become due follow-ups, keeping the same threads in Needs
    // you. Prefer the earlier date so a future follow-up cannot hide a pin.
    let legacy = record(Some(data.get("pinned").filter(|v| !v.is_null()).unwrap_or(&empty)), "legacy pinned")?;
    for (raw_id, raw_mark) in legacy {
        let id = assert_hex64(raw_id, "root id")?;
        let pin = record(Some(raw_mark), "pin")?;
        let at = assert_iso(pin.get("at"), "at")?;
        let earlier = match marks.follow_ups.get(&id) {
            None => true,
            Some(existing) => parse_ms(&at) < parse_ms(&existing.due),
        };
        if earlier {
            marks.follow_ups.insert(id, FollowUpMark { due: at.clone(), at });
        }
    }
    for (id, mark) in section("seeds")? {
        marks.seeds.insert(assert_uuid(id)?, parse_seed(mark)?);
    }
    for (id, mark) in section("proposals")? {
        marks.proposals.insert(assert_hex64(id, "root id")?, parse_proposal_mark(mark, None)?);
    }
    // Undo records are short-lived conveniences: drop any that do not parse
    // rather than refuse the whole store.
    for (id, mark) in section("undo").into_iter().flatten() {
        if let (Ok(id), Ok(mark)) = (assert_hex64(id, "root id"), serde_json::from_value::<UndoMark>(mark.clone())) {
            marks.undo.insert(id, mark);
        }
    }
    Ok(TriageStore { revision, marks })
}

/// One settle request item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleInput {
    /// Thread root.
    pub root_id: String,
    /// Event the settle covers.
    pub up_to: String,
    /// Its time.
    pub up_to_at: String,
}

/// An accept request item: the suggestion id the owner reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptItem {
    /// Thread root.
    pub root_id: String,
    /// The suggestion's id.
    pub proposal_id: String,
}

/// A thread's latest relay event, filled in by the server for `accept`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentEvent {
    /// Event id.
    pub id: String,
    /// Event time.
    pub at: String,
}

/// Every triage mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriageAction {
    /// Settle threads.
    Settle(Vec<SettleInput>),
    /// Remove settle bookmarks.
    Unsettle(Vec<String>),
    /// Snooze threads.
    Snooze {
        /// Threads.
        root_ids: Vec<String>,
        /// Preset.
        preset: SnoozePreset,
    },
    /// Snooze threads until a chosen instant.
    SnoozeUntil {
        /// Threads.
        root_ids: Vec<String>,
        /// Normalised ISO expiry.
        until: String,
    },
    /// Wake snoozed or settled threads.
    Wake(Vec<String>),
    /// Set a channel priority.
    Priority {
        /// Channel.
        channel_id: String,
        /// Priority.
        priority: ChannelPriority,
    },
    /// Set a follow-up date.
    FollowUp {
        /// Threads.
        root_ids: Vec<String>,
        /// Due (ISO, ms).
        due: String,
    },
    /// Clear follow-ups.
    ClearFollowUp(Vec<String>),
    /// Capture a seed.
    Seed {
        /// Seed id (server generated).
        id: String,
        /// Text.
        text: String,
        /// Resurface time.
        resurface_at: String,
    },
    /// Move a seed's resurface time.
    SeedResurface {
        /// Seed id.
        id: String,
        /// New time.
        resurface_at: String,
    },
    /// Remove a seed.
    SeedDone(String),
    /// Drop suggestions.
    Dismiss(Vec<String>),
    /// Accept settle suggestions the owner reviewed. `current` is filled in by
    /// the server, never the client.
    Accept {
        /// Reviewed suggestions.
        items: Vec<AcceptItem>,
        /// Root → latest relay event.
        current: Option<BTreeMap<String, CurrentEvent>>,
    },
    /// Beekeeper only (proposals route); `parse_triage_action` never returns it.
    Propose(Vec<ProposalInput>),
    /// Reverse the latest settle or snooze of each thread, if it is recent and
    /// nothing else changed the thread since.
    Undo(Vec<String>),
}

/// How long a settle, snooze or accepted suggestion can be undone. Clients
/// show Undo for 5 seconds; the rest is slack for a slow network.
pub const UNDO_MS: i64 = 60_000;

/// Threads whose change this action records for undo.
fn undoable_roots(action: &TriageAction) -> Vec<&String> {
    match action {
        TriageAction::Settle(items) => items.iter().map(|item| &item.root_id).collect(),
        TriageAction::Snooze { root_ids, .. } | TriageAction::SnoozeUntil { root_ids, .. } => root_ids.iter().collect(),
        TriageAction::Accept { items, .. } => items.iter().map(|item| &item.root_id).collect(),
        _ => Vec::new(),
    }
}

fn undo_live(mark: &UndoMark, now: i64) -> bool {
    parse_ms(&mark.expires).is_some_and(|expires| expires > now)
}

impl TriageAction {
    /// The action's wire name (used by the device-scope gate).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Settle(_) => "settle",
            Self::Unsettle(_) => "unsettle",
            Self::Snooze { .. } | Self::SnoozeUntil { .. } => "snooze",
            Self::Wake(_) => "wake",
            Self::Priority { .. } => "priority",
            Self::FollowUp { .. } => "follow_up",
            Self::ClearFollowUp(_) => "clear_follow_up",
            Self::Seed { .. } => "seed",
            Self::SeedResurface { .. } => "seed_resurface",
            Self::SeedDone(_) => "seed_done",
            Self::Dismiss(_) => "dismiss",
            Self::Accept { .. } => "accept",
            Self::Propose(_) => "propose",
            Self::Undo(_) => "undo",
        }
    }
}

/// A future ISO date, within reach (follow-ups and seed resurfacing).
fn future_iso(value: Option<&Value>, label: &str, now: i64) -> Res<String> {
    let iso = assert_iso(value, label)?;
    let at = parse_ms(&iso).ok_or_else(|| Error::new(format!("{label} must be an ISO timestamp")))?;
    if at > now + MAX_FUTURE_MS {
        return Err(Error::new(format!("{label} is too far ahead")));
    }
    Ok(iso_ms(at))
}

fn id_list(raw: Option<&Value>) -> Res<Vec<String>> {
    match raw {
        Some(Value::Array(ids)) if !ids.is_empty() && ids.len() <= MAX_BATCH => {
            ids.iter().map(|id| assert_hex64(&js_string(Some(id)), "root id")).collect()
        }
        _ => Err(Error::new("rootIds must be a non-empty array")),
    }
}

fn item_list(raw: Option<&Value>) -> Res<&Vec<Value>> {
    match raw {
        Some(Value::Array(items)) if !items.is_empty() && items.len() <= MAX_BATCH => Ok(items),
        _ => Err(Error::new("items must be a non-empty array")),
    }
}

/// Validate an untrusted POST body into a typed action.
pub fn parse_triage_action(raw: &Value, now: i64) -> Res<TriageAction> {
    let body = record(Some(raw), "request")?;
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "settle" => {
            let items = item_list(body.get("items"))?
                .iter()
                .map(|item| {
                    let data = record(Some(item), "item")?;
                    Ok(SettleInput {
                        root_id: assert_hex64(&js_string(data.get("rootId")), "root id")?,
                        up_to: assert_hex64(&js_string(data.get("upTo")), "upTo")?,
                        up_to_at: assert_iso(data.get("upToAt"), "upToAt")?,
                    })
                })
                .collect::<Res<Vec<_>>>()?;
            Ok(TriageAction::Settle(items))
        }
        "unsettle" => Ok(TriageAction::Unsettle(id_list(body.get("rootIds"))?)),
        "wake" => Ok(TriageAction::Wake(id_list(body.get("rootIds"))?)),
        "undo" => Ok(TriageAction::Undo(id_list(body.get("rootIds"))?)),
        "clear_follow_up" => Ok(TriageAction::ClearFollowUp(id_list(body.get("rootIds"))?)),
        "dismiss" => Ok(TriageAction::Dismiss(id_list(body.get("rootIds"))?)),
        "accept" => {
            let items = item_list(body.get("items"))?
                .iter()
                .map(|item| {
                    let data = record(Some(item), "item")?;
                    Ok(AcceptItem {
                        root_id: assert_hex64(&js_string(data.get("rootId")), "root id")?,
                        proposal_id: assert_uuid(&js_string(data.get("proposalId")))?,
                    })
                })
                .collect::<Res<Vec<_>>>()?;
            Ok(TriageAction::Accept { items, current: None })
        }
        "follow_up" => Ok(TriageAction::FollowUp {
            root_ids: id_list(body.get("rootIds"))?,
            due: future_iso(body.get("due"), "due", now)?,
        }),
        "seed" => Ok(TriageAction::Seed {
            id: Uuid::new_v4().to_string(),
            text: seed_text(body.get("text"))?,
            resurface_at: future_iso(body.get("resurfaceAt"), "resurfaceAt", now)?,
        }),
        "seed_resurface" => Ok(TriageAction::SeedResurface {
            id: assert_uuid(&js_string(body.get("id")))?,
            resurface_at: future_iso(body.get("resurfaceAt"), "resurfaceAt", now)?,
        }),
        "seed_done" => Ok(TriageAction::SeedDone(assert_uuid(&js_string(body.get("id")))?)),
        "snooze" if body.get("until").is_some() => {
            let until = future_iso(body.get("until"), "until", now)?;
            if parse_ms(&until).is_none_or(|at| at <= now) {
                return Err(Error::new("until must be in the future"));
            }
            Ok(TriageAction::SnoozeUntil { root_ids: id_list(body.get("rootIds"))?, until })
        }
        "snooze" => {
            let preset = match body.get("preset").and_then(Value::as_str) {
                Some("1h") => SnoozePreset::OneHour,
                Some("tomorrow") => SnoozePreset::Tomorrow,
                Some("monday") => SnoozePreset::Monday,
                Some("pool") => SnoozePreset::Pool,
                _ => return Err(Error::new("invalid snooze preset")),
            };
            Ok(TriageAction::Snooze { root_ids: id_list(body.get("rootIds"))?, preset })
        }
        "priority" => {
            let priority =
                body.get("priority").and_then(parse_priority).ok_or_else(|| Error::new("invalid priority"))?;
            Ok(TriageAction::Priority { channel_id: assert_uuid(&js_string(body.get("channelId")))?, priority })
        }
        _ => Err(Error::new("unknown action")),
    }
}

/// Pure state transition; returns a store equal to `current` when nothing
/// changes (the revision is then unchanged).
pub fn apply_triage_action(current: &TriageStore, action: &TriageAction, now: i64) -> Res<TriageStore> {
    apply_in_zone(current, action, now, melbourne())
}

fn apply_in_zone(current: &TriageStore, action: &TriageAction, now: i64, tz: Tz) -> Res<TriageStore> {
    let at = iso_ms(now);
    let mut next = current.marks.clone();
    let mut changed = false;
    match action {
        TriageAction::Settle(items) => {
            for item in items {
                let previous = next.settled.get(&item.root_id);
                // Never move a bookmark backwards: a stale client cannot
                // unsettle newer work.
                if let Some(previous) = previous {
                    if parse_ms(&previous.up_to_at) > parse_ms(&item.up_to_at) {
                        continue;
                    }
                    if previous.up_to == item.up_to
                        && !next.snoozed.contains_key(&item.root_id)
                        && !next.follow_ups.contains_key(&item.root_id)
                        && !next.proposals.contains_key(&item.root_id)
                    {
                        continue;
                    }
                }
                next.settled.insert(
                    item.root_id.clone(),
                    SettleMark { up_to: item.up_to.clone(), up_to_at: item.up_to_at.clone(), at: at.clone() },
                );
                next.snoozed.remove(&item.root_id);
                // Settling ends the owner's own holds on the thread too.
                next.follow_ups.remove(&item.root_id);
                next.proposals.remove(&item.root_id);
                changed = true;
            }
        }
        TriageAction::Unsettle(ids) => {
            for id in ids {
                changed |= next.settled.remove(id).is_some();
            }
        }
        TriageAction::Snooze { root_ids, preset } => {
            let until = snooze_until(*preset, now, tz);
            for id in root_ids {
                next.snoozed.insert(id.clone(), SnoozeMark { until: until.clone(), at: at.clone() });
                changed = true;
            }
        }
        TriageAction::SnoozeUntil { root_ids, until } => {
            for id in root_ids {
                next.snoozed.insert(id.clone(), SnoozeMark { until: until.clone(), at: at.clone() });
                changed = true;
            }
        }
        TriageAction::Wake(ids) => {
            for id in ids {
                changed |= next.snoozed.remove(id).is_some();
                changed |= next.settled.remove(id).is_some();
            }
        }
        TriageAction::Priority { channel_id, priority } => {
            if *priority == ChannelPriority::Normal {
                changed |= next.priority.remove(channel_id).is_some();
            } else if next.priority.get(channel_id) != Some(priority) {
                next.priority.insert(channel_id.clone(), *priority);
                changed = true;
            }
        }
        TriageAction::FollowUp { root_ids, due } => {
            for id in root_ids {
                next.follow_ups.insert(id.clone(), FollowUpMark { due: due.clone(), at: at.clone() });
                changed = true;
            }
        }
        TriageAction::ClearFollowUp(ids) => {
            for id in ids {
                changed |= next.follow_ups.remove(id).is_some();
            }
        }
        TriageAction::Seed { id, text, resurface_at } => {
            if next.seeds.len() >= MAX_SEEDS {
                return Err(Error::new(format!("at most {MAX_SEEDS} seeds")));
            }
            next.seeds.insert(
                id.clone(),
                SeedMark { text: text.clone(), resurface_at: resurface_at.clone(), at: at.clone() },
            );
            changed = true;
        }
        TriageAction::SeedResurface { id, resurface_at } => {
            if let Some(seed) = next.seeds.get_mut(id) {
                seed.resurface_at = resurface_at.clone();
                changed = true;
            }
        }
        TriageAction::SeedDone(id) => {
            changed |= next.seeds.remove(id).is_some();
        }
        TriageAction::Dismiss(ids) => {
            for id in ids {
                changed |= next.proposals.remove(id).is_some();
            }
        }
        TriageAction::Accept { items, current: latest } => {
            for item in items {
                let id = &item.root_id;
                let Some(proposal) = next.proposals.get(id) else { continue };
                // Only the exact suggestion the owner reviewed, and only a settle.
                if proposal.id != item.proposal_id || proposal.verdict != ProposalVerdict::Settle {
                    continue;
                }
                let Some(latest) = latest.as_ref().and_then(|map| map.get(id)) else {
                    continue; // unknown: refuse
                };
                if latest.id != proposal.up_to {
                    continue; // stale: refuse
                }
                // The bookmark time comes from the relay event, never the proposal.
                let covers = match next.settled.get(id) {
                    None => true,
                    Some(previous) => parse_ms(&previous.up_to_at) <= parse_ms(&latest.at),
                };
                if covers {
                    next.settled.insert(
                        id.clone(),
                        SettleMark { up_to: latest.id.clone(), up_to_at: latest.at.clone(), at: at.clone() },
                    );
                }
                next.snoozed.remove(id);
                next.follow_ups.remove(id);
                next.proposals.remove(id);
                changed = true;
            }
        }
        TriageAction::Propose(items) => {
            for item in items {
                if !next.proposals.contains_key(&item.root_id) && next.proposals.len() >= MAX_PROPOSALS {
                    prune_oldest_by_iso(&mut next.proposals, PROPOSAL_PRUNE_KEEP, |m| &m.at);
                }
                next.proposals.insert(item.root_id.clone(), item.mark.clone());
                changed = true;
            }
        }
        TriageAction::Undo(ids) => {
            for id in ids {
                let Some(mark) = next.undo.get(id).cloned() else { continue };
                if !undo_live(&mark, now) || next.root(id) != mark.after {
                    continue;
                }
                next.set_root(id, mark.before);
                next.undo.remove(id);
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(current.clone());
    }
    let roots = undoable_roots(action);
    if !roots.is_empty() {
        next.undo.retain(|_, mark| undo_live(mark, now));
        for id in roots {
            let (before, after) = (current.marks.root(id), next.root(id));
            if before != after {
                next.undo.insert(id.clone(), UndoMark { before, after, expires: iso_ms(now + UNDO_MS) });
            }
        }
    }
    prune_triage_marks(&mut next);
    Ok(TriageStore { revision: current.revision + 1, marks: next })
}

fn prune_oldest_by_iso<T, F>(map: &mut BTreeMap<String, T>, keep: usize, ts: F)
where
    F: Fn(&T) -> &str,
{
    if map.len() <= keep {
        return;
    }
    let overflow = map.len() - keep;
    let mut ordered: Vec<(i64, String)> =
        map.iter().map(|(k, v)| (parse_ms(ts(v)).unwrap_or(i64::MIN), k.clone())).collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, key) in ordered.into_iter().take(overflow) {
        map.remove(&key);
    }
}

fn prune_triage_marks(marks: &mut TriageMarks) {
    prune_oldest_by_iso(&mut marks.settled, SETTLED_PRUNE_KEEP, |m| &m.at);
    prune_oldest_by_iso(&mut marks.proposals, PROPOSAL_PRUNE_KEEP, |m| &m.at);
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    #[test]
    fn prune_oldest_by_iso_drops_oldest_marks_and_preserves_newest() {
        let mut map = BTreeMap::new();
        for i in 0..5_i64 {
            map.insert(
                format!("{i:064x}"),
                SettleMark {
                    up_to: format!("{i:064x}"),
                    up_to_at: iso_ms(1_000 + i * 1_000),
                    at: iso_ms(10_000 + i * 1_000),
                },
            );
        }
        prune_oldest_by_iso(&mut map, 3, |m| &m.at);
        assert_eq!(map.len(), 3);
        assert!(!map.contains_key(&format!("{:064x}", 0)));
        assert!(!map.contains_key(&format!("{:064x}", 1)));
        assert!(map.contains_key(&format!("{:064x}", 2)));
        assert!(map.contains_key(&format!("{:064x}", 3)));
        assert!(map.contains_key(&format!("{:064x}", 4)));
    }
}
