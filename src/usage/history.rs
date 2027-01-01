//! A record of quota readings: one JSON line per snapshot, every ten minutes,
//! in `usage-history.jsonl` in the state directory. [`super::patterns`] learns
//! from it. The timer only copies the reading `/api/usage` already serves.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use super::patterns::Patterns;
use super::types::*;
use crate::error::{Error, Res};
use crate::jstime::{now_ms, parse_ms};
use crate::state::AppState;

/// Minutes between snapshots.
pub const SNAPSHOT_MINUTES: i64 = 10;
const SNAPSHOT_MS: i64 = SNAPSHOT_MINUTES * 60_000;
const DAY_MS: i64 = 86_400_000;
/// Days of history kept.
pub const KEEP_DAYS: i64 = 90;
/// Snapshots in one `GET /api/history` reply (about two weeks).
pub const PAGE: usize = 2_000;
/// What hive-api and the quota helper both add to the note of a repeated reading.
const REPEATED_NOTE: &str = "(Showing the last successful reading";

/// How a provider's reading went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadingStatus {
    /// A new reading.
    Ok,
    /// The refresh failed and the feed repeated an older reading.
    Stale,
    /// The refresh failed.
    Error,
    /// The feed reports no configuration for this provider.
    NotConfigured,
}

impl From<&UsageProvider> for ReadingStatus {
    fn from(provider: &UsageProvider) -> Self {
        match provider.status {
            UsageProviderStatus::Ok if provider.note.contains(REPEATED_NOTE) => Self::Stale,
            UsageProviderStatus::Ok => Self::Ok,
            UsageProviderStatus::Error => Self::Error,
            UsageProviderStatus::NotConfigured => Self::NotConfigured,
        }
    }
}

/// One saved metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricReading {
    /// Label.
    pub label: String,
    /// Value.
    #[serde(serialize_with = "js_number")]
    pub value: f64,
    /// Unit.
    pub unit: MetricUnit,
    /// When the window resets (ISO 8601).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Window length in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js_number_opt")]
    pub window_seconds: Option<f64>,
}

/// One provider in a snapshot. Metrics are only saved from a new reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderReading {
    /// Provider id.
    pub id: String,
    /// How the reading went.
    pub status: ReadingStatus,
    /// Readings.
    #[serde(default)]
    pub metrics: Vec<MetricReading>,
}

/// Every configured provider at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// When the readings were taken (ISO 8601).
    pub at: String,
    /// Providers.
    pub providers: Vec<ProviderReading>,
}

impl From<&UsagePayload> for Snapshot {
    /// Notes are left out: they are free text from the feed.
    fn from(payload: &UsagePayload) -> Self {
        let providers = payload
            .providers
            .iter()
            .map(|p| (p, ReadingStatus::from(p)))
            .filter(|(_, status)| *status != ReadingStatus::NotConfigured)
            .map(|(p, status)| ProviderReading {
                id: p.id.clone(),
                status,
                metrics: if status == ReadingStatus::Ok {
                    p.metrics.iter().map(metric_reading).collect()
                } else {
                    vec![]
                },
            })
            .collect();
        Self { at: payload.refreshed_at.clone(), providers }
    }
}

fn metric_reading(m: &UsageMetric) -> MetricReading {
    MetricReading {
        label: m.label.clone(),
        value: m.value,
        unit: m.unit,
        resets_at: m.resets_at.clone(),
        window_seconds: m.window_seconds,
    }
}

/// The `GET /api/history` body.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    /// Minutes between snapshots.
    pub snapshot_minutes: i64,
    /// Oldest first.
    pub snapshots: Vec<Snapshot>,
    /// Pass this as `since` for the next page; `null` on the last one.
    pub next_since: Option<String>,
}

/// The history file and what was last learned from it.
pub struct UsageHistory {
    path: PathBuf,
    learned: Mutex<Option<(Tz, Arc<Patterns>)>>,
}

impl UsageHistory {
    /// History kept at `path`, which need not exist yet.
    pub fn new(path: PathBuf) -> Self {
        Self { path, learned: Mutex::new(None) }
    }

    /// Take a snapshot now and then on every ten-minute mark. Off without a quota feed.
    pub fn spawn(state: AppState) {
        if state.config.usage_source_url.is_none() {
            return;
        }
        tokio::spawn(async move {
            let mut pruned_at = 0;
            loop {
                let payload = state.usage.get(&state.config, false).await;
                if let Err(error) = state.history.append(&Snapshot::from(&payload)).await {
                    tracing::warn!(%error, "could not save a quota snapshot");
                }
                let now = now_ms();
                if now - pruned_at >= DAY_MS {
                    pruned_at = now;
                    if let Err(error) = state.history.prune(now - KEEP_DAYS * DAY_MS).await {
                        tracing::warn!(%error, "could not trim the quota history");
                    }
                }
                let wait = SNAPSHOT_MS - now_ms().rem_euclid(SNAPSHOT_MS);
                tokio::time::sleep(Duration::from_millis(wait.unsigned_abs())).await;
            }
        });
    }

    /// Add one line to the file.
    pub async fn append(&self, snapshot: &Snapshot) -> Res<()> {
        let line = serde_json::to_vec(snapshot)?;
        self.write(move |path| append_line(path, line)).await
    }

    /// Drop snapshots from before `cutoff`.
    pub async fn prune(&self, cutoff: i64) -> Res<()> {
        self.write(move |path| prune_file(path, cutoff)).await
    }

    async fn write(&self, work: impl FnOnce(&Path) -> Res<()> + Send + 'static) -> Res<()> {
        let lock = crate::state_file::lock_for(&self.path);
        let _writing = lock.lock().await;
        let result = self.blocking(work).await;
        if let Ok(mut learned) = self.learned.lock() {
            *learned = None;
        }
        result
    }

    async fn blocking<T: Send + 'static>(&self, work: impl FnOnce(&Path) -> Res<T> + Send + 'static) -> Res<T> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || work(&path)).await.map_err(|error| Error::new(error.to_string()))?
    }

    /// Snapshots taken after `since`, oldest first, optionally for one provider.
    pub async fn page(&self, since: i64, provider: Option<String>) -> Res<HistoryPage> {
        self.blocking(move |path| {
            let mut snapshots = Vec::new();
            let mut more = false;
            for_each_snapshot(path, |at, mut snapshot| {
                if at <= since {
                    return true;
                }
                if let Some(id) = &provider {
                    snapshot.providers.retain(|p| p.id == *id);
                    if snapshot.providers.is_empty() {
                        return true;
                    }
                }
                more = snapshots.len() == PAGE;
                if !more {
                    snapshots.push(snapshot);
                }
                !more
            })?;
            let next_since = snapshots.last().filter(|_| more).map(|s: &Snapshot| s.at.clone());
            Ok(HistoryPage { snapshot_minutes: SNAPSHOT_MINUTES, snapshots, next_since })
        })
        .await
    }

    /// What the whole file shows, with hours of the day in `tz`. Kept until
    /// the next snapshot, because reading three months takes a moment.
    pub async fn patterns(&self, tz: Tz) -> Res<Arc<Patterns>> {
        // Writers wait, so a result from before a snapshot is never kept after it.
        let lock = crate::state_file::lock_for(&self.path);
        let _reading = lock.lock().await;
        if let Ok(learned) = self.learned.lock() {
            if let Some((_, patterns)) = learned.as_ref().filter(|(known, _)| *known == tz) {
                return Ok(patterns.clone());
            }
        }
        let patterns = self
            .blocking(move |path| {
                let mut patterns = Patterns::new(tz);
                for_each_snapshot(path, |at, snapshot| {
                    patterns.add(at, &snapshot);
                    true
                })?;
                Ok(Arc::new(patterns))
            })
            .await?;
        if let Ok(mut learned) = self.learned.lock() {
            *learned = Some((tz, patterns.clone()));
        }
        Ok(patterns)
    }
}

/// Calls `visit` for each readable line until it returns `false`. A missing
/// file is empty, and a damaged line (a crash mid-write) is skipped.
fn for_each_snapshot(path: &Path, mut visit: impl FnMut(i64, Snapshot) -> bool) -> Res<()> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for line in BufReader::new(file).split(b'\n') {
        let Ok(snapshot) = serde_json::from_slice::<Snapshot>(&line?) else { continue };
        let Some(at) = parse_ms(&snapshot.at) else { continue };
        if !visit(at, snapshot) {
            break;
        }
    }
    Ok(())
}

fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn append_line(path: &Path, mut line: Vec<u8>) -> Res<()> {
    if let Some(parent) = path.parent() {
        crate::state_file::create_private_dir_now(parent)?;
    }
    let mut file = private(OpenOptions::new().read(true).append(true).create(true)).open(path)?;
    // A crash can leave half a line behind. Start a new one after it.
    if file.seek(SeekFrom::End(0))? > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            line.insert(0, b'\n');
        }
    }
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}

fn prune_file(path: &Path, cutoff: i64) -> Res<()> {
    let mut oldest = None;
    for_each_snapshot(path, |at, _| {
        oldest = Some(at);
        false
    })?;
    if oldest.is_none_or(|at| at >= cutoff) {
        return Ok(());
    }
    let temporary = PathBuf::from(format!("{}.{}.tmp", path.display(), uuid::Uuid::new_v4()));
    let rewritten = rewrite_from(path, &temporary, cutoff);
    if rewritten.is_err() {
        // Best effort: the original file is untouched.
        let _ = std::fs::remove_file(&temporary);
    }
    rewritten
}

fn rewrite_from(path: &Path, temporary: &Path, cutoff: i64) -> Res<()> {
    let mut out = BufWriter::new(private(OpenOptions::new().write(true).create_new(true)).open(temporary)?);
    let mut failed = None;
    for_each_snapshot(path, |at, snapshot| {
        if at < cutoff {
            return true;
        }
        let written = serde_json::to_writer(&mut out, &snapshot).map_err(Error::from);
        failed = written.and_then(|()| out.write_all(b"\n").map_err(Error::from)).err();
        failed.is_none()
    })?;
    if let Some(error) = failed {
        return Err(error);
    }
    out.into_inner().map_err(|error| Error::new(error.to_string()))?.sync_all()?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jstime::iso_ms;

    const NOW: i64 = 1_790_726_400_000;

    fn snapshot(at: i64, value: f64) -> Snapshot {
        let metric = UsageMetric::plain("Weekly", value, MetricUnit::Percent);
        let provider = |id: &str, status, note: &str| UsageProvider {
            id: id.into(),
            label: id.into(),
            status,
            scope: "scope".into(),
            note: note.into(),
            metrics: vec![metric.clone()],
        };
        Snapshot::from(&UsagePayload {
            refreshed_at: iso_ms(at),
            cache_seconds: 300,
            providers: vec![
                provider("a", UsageProviderStatus::Ok, "private note"),
                provider(
                    "b",
                    UsageProviderStatus::Ok,
                    "n (Showing the last successful reading; the latest refresh failed.)",
                ),
                provider("c", UsageProviderStatus::NotConfigured, ""),
            ],
        })
    }

    fn store() -> (tempfile::TempDir, UsageHistory) {
        let dir = tempfile::tempdir().expect("dir");
        let history = UsageHistory::new(dir.path().join("state").join("usage-history.jsonl"));
        (dir, history)
    }

    #[test]
    fn a_repeated_reading_is_marked_and_not_saved_as_new() {
        let s = snapshot(NOW, 5.0);
        assert_eq!(s.providers.len(), 2);
        assert_eq!((s.providers[0].status, s.providers[0].metrics.len()), (ReadingStatus::Ok, 1));
        assert_eq!((s.providers[1].status, s.providers[1].metrics.len()), (ReadingStatus::Stale, 0));
        assert!(!serde_json::to_string(&s).expect("json").contains("private note"));
    }

    #[tokio::test]
    async fn snapshots_survive_a_restart_and_a_half_written_line() {
        let (_dir, history) = store();
        assert_eq!(history.page(0, None).await.expect("empty").snapshots, vec![]);
        history.append(&snapshot(NOW, 1.0)).await.expect("append");
        let mut file = OpenOptions::new().append(true).open(&history.path).expect("open");
        file.write_all(br#"{"at":"2026-"#).expect("torn");
        let reopened = UsageHistory::new(history.path.clone());
        reopened.append(&snapshot(NOW + SNAPSHOT_MS, 2.0)).await.expect("append");
        let page = reopened.page(0, None).await.expect("page");
        assert_eq!(page.snapshots, vec![snapshot(NOW, 1.0), snapshot(NOW + SNAPSHOT_MS, 2.0)]);
        assert_eq!(page.next_since, None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&history.path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn pages_filter_by_time_and_provider() {
        let (_dir, history) = store();
        let lines: Vec<u8> = (0..PAGE as i64 + 3)
            .flat_map(|i| {
                let mut line = serde_json::to_vec(&snapshot(NOW + i * SNAPSHOT_MS, 1.0)).expect("json");
                line.push(b'\n');
                line
            })
            .collect();
        std::fs::create_dir_all(history.path.parent().expect("parent")).expect("dir");
        std::fs::write(&history.path, lines).expect("write");
        let first = history.page(NOW, Some("a".into())).await.expect("first");
        assert_eq!(first.snapshots.len(), PAGE);
        assert!(first.snapshots.iter().all(|s| s.providers.len() == 1));
        let next = first.next_since.expect("next page");
        let second = history.page(parse_ms(&next).expect("time"), Some("a".into())).await.expect("second");
        assert_eq!((second.snapshots.len(), second.next_since), (2, None));
        assert!(history.page(0, Some("nobody".into())).await.expect("none").snapshots.is_empty());
    }

    #[tokio::test]
    async fn prune_drops_only_old_snapshots() {
        let (_dir, history) = store();
        for day in 0..3 {
            history.append(&snapshot(NOW + day * DAY_MS, 1.0)).await.expect("append");
        }
        history.prune(NOW + DAY_MS).await.expect("prune");
        let kept = history.page(0, None).await.expect("page").snapshots;
        assert_eq!(kept, vec![snapshot(NOW + DAY_MS, 1.0), snapshot(NOW + 2 * DAY_MS, 1.0)]);
        let files = std::fs::read_dir(history.path.parent().expect("parent")).expect("dir").count();
        assert_eq!(files, 1, "temporary file left behind");
    }

    #[tokio::test]
    async fn a_new_snapshot_refreshes_what_was_learned() {
        let (_dir, history) = store();
        assert_eq!(history.patterns(Tz::UTC).await.expect("patterns").snapshots, 0);
        history.append(&snapshot(NOW, 1.0)).await.expect("append");
        assert_eq!(history.patterns(Tz::UTC).await.expect("patterns").snapshots, 1);
    }
}
