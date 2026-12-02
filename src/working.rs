//! Ephemeral agent activity from the harness's active 💬 reactions.
use crate::db::RelayData;
use crate::error::Res;
use crate::hex_id::{assert_uuid, is_hex64};
use crate::jstime::{iso_ms, parse_ms};
use serde::{Deserialize, Serialize};

/// A bot working in one thread, expiring if its harness fails to clean up.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkingEntry {
    /// Project or DM UUID.
    pub channel_id: String,
    /// Thread root event ID.
    pub root_id: String,
    /// Working agent identity.
    pub pubkey: String,
    /// One hour after the working reaction was added.
    pub expires_at: String,
}

/// Lightweight snapshot, separate from triage/message history.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingSnapshot {
    /// Snapshot collection time.
    pub generated_at: String,
    /// Only active bot reactions in projects the owner can read.
    pub entries: Vec<WorkingEntry>,
}

/// Validate database rows and expire orphaned working reactions.
pub fn entries_from_rows(rows: &[String], now: i64) -> Vec<WorkingEntry> {
    rows.iter()
        .filter_map(|row| serde_json::from_str::<WorkingEntry>(row).ok())
        .filter(|e| {
            assert_uuid(&e.channel_id).is_ok()
                && is_hex64(&e.root_id)
                && is_hex64(&e.pubkey)
                && parse_ms(&e.expires_at).is_some_and(|at| at > now)
        })
        .collect()
}

/// Read active work without changing relay or triage state.
pub async fn snapshot(relay: &dyn RelayData, now: i64) -> Res<WorkingSnapshot> {
    let rows = relay.working_rows().await?;
    Ok(WorkingSnapshot { generated_at: iso_ms(now), entries: entries_from_rows(&rows, now) })
}
