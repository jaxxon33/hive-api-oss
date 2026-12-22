//! Shared, read-only change sampler. Held requests do not each query Postgres.
use crate::{error::Res, state::AppState, working::WorkingSnapshot};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
/// A lightweight change notification.
pub struct ChangeSnapshot {
    /// Opaque cursor for messages, triage and active work.
    pub cursor: String,
    /// Opaque cursor for message/project/triage changes only.
    pub data_cursor: String,
    /// Current activity; no full message history is sent on this connection.
    pub working: WorkingSnapshot,
}
#[derive(Default)]
/// One sampler/cache shared by all active clients.
pub struct ChangeService {
    cache: Mutex<Option<(Instant, ChangeSnapshot)>>,
    /// Clock time (ms) by which the current `data_cursor` had been read; 0
    /// before the first sample.
    data_since: AtomicI64,
}
impl ChangeService {
    /// Rows read from this moment on include every change clients know about.
    pub fn data_since(&self) -> i64 {
        self.data_since.load(Ordering::Acquire)
    }
    /// Sample at most once per two seconds, across all clients.
    pub async fn sample(&self, state: &AppState) -> Res<ChangeSnapshot> {
        let mut cache = self.cache.lock().await;
        if let Some((at, snapshot)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(2) {
                return Ok(snapshot.clone());
            }
        }
        let rows = state.relay.change_rows().await?;
        let triage = crate::triage::store_io::read_triage_store(&state.config.triage_store_path()).await?;
        let working = crate::working::snapshot(state.relay.as_ref(), crate::jstime::now_ms()).await?;
        let data_cursor = hash(&serde_json::to_vec(&(rows, triage.revision))?);
        let cursor = hash(&serde_json::to_vec(&(&data_cursor, &working.entries))?);
        let snapshot = ChangeSnapshot { cursor, data_cursor, working };
        if cache.as_ref().is_none_or(|(_, last)| last.data_cursor != snapshot.data_cursor) {
            self.data_since.store(crate::jstime::now_ms(), Ordering::Release);
        }
        *cache = Some((Instant::now(), snapshot.clone()));
        Ok(snapshot)
    }
    /// Hold a request until a change or a heartbeat.
    pub async fn wait(self: &Arc<Self>, state: &AppState, cursor: &str) -> Res<ChangeSnapshot> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let mut snapshot = self.sample(state).await?;
            if snapshot.cursor != cursor || Instant::now() >= deadline {
                snapshot.working.generated_at = crate::jstime::iso_ms(crate::jstime::now_ms());
                return Ok(snapshot);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
