//! Reading and updating `triage.json`.

use std::path::Path;

use super::model::TriageStore;
use super::store::{apply_triage_action, parse_triage_store, TriageAction};
use crate::error::Res;
use crate::state_file::{lock_for, read_json, write_json_atomic};

/// Read the store; a missing file is an empty store.
pub async fn read_triage_store(path: &Path) -> Res<TriageStore> {
    match read_json(path).await? {
        Some(raw) => parse_triage_store(&raw),
        None => Ok(TriageStore::default()),
    }
}

/// Apply `action` under the in-process writer lock and persist the result
/// atomically. Nothing is written when the action changes nothing.
pub async fn update_triage_store(path: &Path, action: &TriageAction, now: i64) -> Res<TriageStore> {
    let lock = lock_for(path);
    let _guard = lock.lock().await;
    let current = read_triage_store(path).await?;
    let next = apply_triage_action(&current, action, now)?;
    if next.revision != current.revision {
        write_json_atomic(path, &next).await?;
    }
    Ok(next)
}
