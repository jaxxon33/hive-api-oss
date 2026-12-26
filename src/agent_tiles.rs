//! `GET /api/agent-tiles`: each agent's quota pool and how often the owner
//! messages it, for the rings and order of agent tiles.
//!
//! Pools come from an optional roster file (`HIVE_AGENT_POOLS_FILE`) in the
//! shape the Dispatch agent uses (`pools` keyed by id, `agents` with a
//! `pubkey` and `pool`). The quota rules follow Dispatch's, so a tile, the
//! quota board and Dispatch agree on what is left and what is blocked.

use std::collections::{BTreeMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::hex_id::is_hex64;
use crate::jstime::parse_ms;
use crate::usage::types::{js_number_opt, MetricUnit};
use crate::usage::{UsagePayload, UsageProviderStatus};

/// Windows at least this long have a pace.
const LONG_WINDOW_S: f64 = 6.0 * 86_400.0;
/// Windows at most this long block the pool when nearly used.
const SHORT_WINDOW_S: f64 = 6.0 * 3_600.0;
const MINIMUM_REMAINING_DAYS: f64 = 0.25;
const BLOCKED_AT: f64 = 95.0;

/// How long the use counts may be reused.
pub const USES_TTL_MS: i64 = 60_000;

#[derive(Deserialize)]
struct Roster {
    #[serde(default)]
    pools: BTreeMap<String, Pool>,
    #[serde(default)]
    agents: Vec<RosterAgent>,
}

#[derive(Deserialize)]
struct Pool {
    #[serde(default)]
    title: String,
    provider: Option<String>,
    label_prefix: Option<String>,
    #[serde(default)]
    small: bool,
}

#[derive(Deserialize)]
struct RosterAgent {
    pubkey: String,
    pool: String,
}

/// One agent's pool reading.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentQuota {
    /// Agent pubkey (lowercase hex).
    pub pubkey: String,
    /// Pool id.
    pub pool: String,
    /// Pool title.
    pub pool_title: String,
    /// A local model with no quota.
    pub free: bool,
    /// Percent of the pool left (0–100); `null` when unknown.
    #[serde(serialize_with = "js_number_opt")]
    pub left: Option<f64>,
    /// The pool cannot take work until `resetsAt`.
    pub blocked: bool,
    /// When a blocked pool frees up, or when the window `left` reads resets.
    pub resets_at: Option<String>,
    /// Length of the window `left` reads, so apps can draw a pace tick
    /// (how far through the window we are) that moves between fetches.
    /// `null` when blocked or when the window has no length or reset time.
    #[serde(serialize_with = "js_number_opt")]
    pub window_seconds: Option<f64>,
    /// A very small pool whose percentages overstate real headroom.
    pub small: bool,
}

/// The `/api/agent-tiles` body.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct AgentTiles {
    /// Agents with a known pool.
    pub agents: Vec<AgentQuota>,
    /// Owner messages in the last 30 days that p-tag each pubkey.
    pub uses: BTreeMap<String, u64>,
}

struct Window {
    used: f64,
    seconds: Option<f64>,
    resets_at: Option<(String, i64)>,
}

impl Window {
    fn reset_ms(&self) -> Option<i64> {
        self.resets_at.as_ref().map(|(_, ms)| *ms)
    }

    fn elapsed_percent(&self, now: i64) -> Option<f64> {
        let seconds = self.seconds.filter(|s| *s > 0.0)?;
        let left = (self.reset_ms()? - now) as f64 / 1000.0;
        if left < 0.0 {
            return None;
        }
        Some(((seconds - left) / seconds * 100.0).clamp(0.0, 100.0))
    }

    fn behind(&self, now: i64) -> Option<f64> {
        if self.seconds.is_none_or(|s| s < LONG_WINDOW_S) {
            return None;
        }
        self.elapsed_percent(now).map(|elapsed| elapsed - self.used)
    }

    fn urgency(&self, now: i64) -> Option<f64> {
        let gap = self.behind(now)?;
        let days = ((self.reset_ms()? - now) as f64 / 86_400_000.0).max(MINIMUM_REMAINING_DAYS);
        Some(gap / days)
    }

    fn blocks(&self, now: i64) -> bool {
        if self.used < BLOCKED_AT {
            return false;
        }
        let pending = self.reset_ms().is_none_or(|at| at > now);
        if self.seconds.is_some_and(|s| s > 0.0 && s <= SHORT_WINDOW_S) {
            return pending;
        }
        // A long window at 100% is exhausted until it resets.
        self.used >= 100.0 && pending
    }
}

/// Percent windows of one provider, or `None` when its reading is unusable.
fn pool_windows(usage: &UsagePayload, provider: &str, prefix: Option<&str>) -> Option<Vec<Window>> {
    let entry = usage.providers.iter().find(|p| p.id == provider)?;
    if entry.status != UsageProviderStatus::Ok {
        return None;
    }
    let metrics: Vec<_> = entry.metrics.iter().filter(|m| m.unit == MetricUnit::Percent).collect();
    let labels: HashSet<&str> = metrics.iter().map(|m| m.label.as_str()).collect();
    let windows: Vec<Window> = metrics
        .iter()
        .filter(|m| prefix.is_none_or(|p| p.is_empty() || m.label.starts_with(p)))
        // "Weekly · Chat" is a share of "Weekly"; only totals say what is left.
        .filter(|m| m.label.rsplit_once(" · ").is_none_or(|(parent, _)| !labels.contains(parent)))
        .map(|m| Window {
            used: m.value,
            seconds: m.window_seconds,
            resets_at: m.resets_at.as_ref().and_then(|text| parse_ms(text).map(|ms| (text.clone(), ms))),
        })
        .collect();
    (!windows.is_empty()).then_some(windows)
}

/// `(left, blocked, resets_at, window_seconds)` for a metered pool.
fn metered(windows: &[Window], now: i64) -> (Option<f64>, bool, Option<String>, Option<f64>) {
    let top = windows.iter().map(|w| w.used).fold(0.0, f64::max);
    let blockers: Vec<&Window> = windows.iter().filter(|w| w.blocks(now)).collect();
    if !blockers.is_empty() {
        let free_at = if blockers.iter().all(|w| w.resets_at.is_some()) {
            blockers.iter().filter_map(|w| w.resets_at.as_ref()).max_by_key(|(_, ms)| *ms).map(|(t, _)| t.clone())
        } else {
            None
        };
        return (Some((100.0 - top).clamp(0.0, 100.0)), true, free_at, None);
    }
    let best = windows
        .iter()
        .filter_map(|w| w.urgency(now).map(|score| (w, score)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(w, _)| w);
    match best {
        Some(w) => (
            Some((100.0 - w.used).clamp(0.0, 100.0)),
            false,
            w.resets_at.as_ref().map(|(t, _)| t.clone()),
            w.seconds.filter(|s| *s > 0.0),
        ),
        None => (Some((100.0 - top).clamp(0.0, 100.0)), false, None, None),
    }
}

/// Readings for every roster agent with a valid pubkey and a known pool.
/// Without a usage reading, metered pools report `left: null`.
pub fn agent_quotas(roster: &str, usage: Option<&UsagePayload>, now: i64) -> Vec<AgentQuota> {
    let Ok(roster) = serde_json::from_str::<Roster>(roster) else { return Vec::new() };
    roster
        .agents
        .iter()
        .filter_map(|agent| {
            let pubkey = agent.pubkey.to_ascii_lowercase();
            if !is_hex64(&pubkey) {
                return None;
            }
            let pool = roster.pools.get(&agent.pool)?;
            let base = AgentQuota {
                pubkey,
                pool: agent.pool.clone(),
                pool_title: pool.title.clone(),
                free: false,
                left: None,
                blocked: false,
                resets_at: None,
                window_seconds: None,
                small: pool.small,
            };
            let Some(provider) = pool.provider.as_deref() else { return Some(AgentQuota { free: true, ..base }) };
            let windows = usage.and_then(|u| pool_windows(u, provider, pool.label_prefix.as_deref()));
            let Some(mut windows) = windows else { return Some(base) };
            // A cached reading can outlive its reset. It no longer measures
            // available capacity, even if another window is still current.
            windows.retain(|w| w.reset_ms().is_none_or(|at| at > now));
            if windows.is_empty() {
                return Some(base);
            }
            let (left, blocked, resets_at, window_seconds) = metered(&windows, now);
            Some(AgentQuota { left, blocked, resets_at, window_seconds, ..base })
        })
        .collect()
}

/// Parse `{pubkey, uses}` rows, dropping malformed ones.
pub fn uses_from_rows(rows: &[String]) -> BTreeMap<String, u64> {
    #[derive(Deserialize)]
    struct Row {
        pubkey: String,
        uses: u64,
    }
    rows.iter()
        .filter_map(|row| serde_json::from_str::<Row>(row).ok())
        .filter(|row| is_hex64(&row.pubkey))
        .map(|row| (row.pubkey.to_ascii_lowercase(), row.uses))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jstime::iso_ms;
    use crate::usage::{UsageMetric, UsageProvider};
    use serde_json::json;

    const NOW: i64 = 1_797_000_000_000;
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn metric(label: &str, value: f64, window_s: f64, reset_in_s: i64) -> UsageMetric {
        UsageMetric {
            label: label.into(),
            value,
            unit: MetricUnit::Percent,
            resets_at: Some(iso_ms(NOW + reset_in_s * 1000)),
            starts_at: None,
            window_seconds: Some(window_s),
        }
    }

    fn provider(id: &str, status: UsageProviderStatus, metrics: Vec<UsageMetric>) -> UsageProvider {
        UsageProvider { id: id.into(), label: id.into(), status, scope: String::new(), note: String::new(), metrics }
    }

    fn usage(providers: Vec<UsageProvider>) -> UsagePayload {
        UsagePayload { refreshed_at: iso_ms(NOW), cache_seconds: 300, providers }
    }

    fn roster(agents: &[(&str, &str)]) -> String {
        json!({
            "pools": {
                "claude": {"title": "Claude", "provider": "claude-code"},
                "cursor-auto": {"title": "Cursor Auto", "provider": "cursor", "label_prefix": "Cursor Models"},
                "cursor-other": {"title": "Cursor Other Models", "provider": "cursor", "label_prefix": "Other Models"},
                "tiny": {"title": "Tiny", "provider": "tiny", "small": true},
                "local": {"title": "Local", "health_url": "http://127.0.0.1:1/v1/models"}
            },
            "agents": agents.iter().map(|(pubkey, pool)| json!({"name": "x", "pubkey": pubkey, "pool": pool})).collect::<Vec<_>>()
        })
        .to_string()
    }

    const WEEK: f64 = 7.0 * 86_400.0;
    const FIVE_H: f64 = 5.0 * 3_600.0;

    #[test]
    fn weekly_left_and_short_block() {
        let u = usage(vec![provider(
            "claude-code",
            UsageProviderStatus::Ok,
            vec![metric("5h window", 97.0, FIVE_H, 7_800), metric("Weekly", 6.0, WEEK, 4 * 86_400)],
        )]);
        let q = agent_quotas(&roster(&[(A, "claude")]), Some(&u), NOW);
        assert_eq!(q.len(), 1);
        assert!(q[0].blocked, "a 5-hour window at 95% or more blocks the pool");
        assert_eq!(q[0].resets_at.as_deref(), Some(iso_ms(NOW + 7_800_000).as_str()));
        assert_eq!(q[0].window_seconds, None, "a blocked pool has no pace tick");

        let u = usage(vec![provider(
            "claude-code",
            UsageProviderStatus::Ok,
            vec![metric("5h window", 40.0, FIVE_H, 7_800), metric("Weekly", 6.0, WEEK, 4 * 86_400)],
        )]);
        let q = agent_quotas(&roster(&[(A, "claude")]), Some(&u), NOW);
        assert!(!q[0].blocked);
        assert_eq!(q[0].left, Some(94.0), "left reads the paced weekly window, like the quota board");
        assert_eq!(q[0].resets_at.as_deref(), Some(iso_ms(NOW + 4 * 86_400_000).as_str()));
        assert_eq!(q[0].window_seconds, Some(WEEK), "the window length comes with its reset, for the pace tick");
    }

    #[test]
    fn short_block_expires_after_its_reset() {
        let u =
            usage(vec![provider("claude-code", UsageProviderStatus::Ok, vec![metric("5h window", 99.0, FIVE_H, -60)])]);
        let q = agent_quotas(&roster(&[(A, "claude")]), Some(&u), NOW);
        assert!(!q[0].blocked);
        assert_eq!(q[0].left, None);
    }

    #[test]
    fn expired_week_does_not_mask_current_short_window() {
        let u = usage(vec![provider(
            "claude-code",
            UsageProviderStatus::Ok,
            vec![metric("Weekly", 100.0, WEEK, 0), metric("5h window", 25.0, FIVE_H, 60)],
        )]);
        let q = agent_quotas(&roster(&[(A, "claude")]), Some(&u), NOW);
        assert!(!q[0].blocked);
        assert_eq!(q[0].left, Some(75.0));
    }

    #[test]
    fn weekly_exhausted_blocks_and_label_prefix_splits_one_provider() {
        let u = usage(vec![provider(
            "cursor",
            UsageProviderStatus::Ok,
            vec![
                metric("Cursor Models", 100.0, WEEK, 3 * 86_400),
                metric("Other Models", 56.0, WEEK, 3 * 86_400),
                metric("Other Models · Opus", 99.0, WEEK, 3 * 86_400),
            ],
        )]);
        let q = agent_quotas(&roster(&[(A, "cursor-auto"), (B, "cursor-other")]), Some(&u), NOW);
        assert!(q[0].blocked);
        assert_eq!(q[0].left, Some(0.0));
        assert!(!q[1].blocked, "a share of a total is not a separate window");
        assert_eq!(q[1].left, Some(44.0));
    }

    #[test]
    fn local_unknown_and_invalid_entries() {
        let u = usage(vec![provider("tiny", UsageProviderStatus::Error, vec![metric("Weekly", 1.0, WEEK, 86_400)])]);
        let q = agent_quotas(
            &roster(&[(A, "local"), (B, "tiny"), (C, "missing-pool"), ("not-hex", "claude")]),
            Some(&u),
            NOW,
        );
        assert_eq!(q.len(), 2);
        assert!(q[0].free && q[0].left.is_none());
        assert!(!q[1].free && q[1].left.is_none() && q[1].small, "a failed reading is unknown, not full");
        assert!(agent_quotas("not json", Some(&u), NOW).is_empty());
        let q = agent_quotas(&roster(&[(B, "claude")]), None, NOW);
        assert!(q[0].left.is_none());
    }

    #[test]
    fn serializes_camel_case_with_integral_numbers() {
        let u =
            usage(vec![provider("claude-code", UsageProviderStatus::Ok, vec![metric("Weekly", 6.0, WEEK, 86_400)])]);
        let tiles = AgentTiles {
            agents: agent_quotas(&roster(&[(A, "claude")]), Some(&u), NOW),
            uses: uses_from_rows(&[json!({"pubkey": B, "uses": 3}).to_string()]),
        };
        let value = serde_json::to_value(&tiles).unwrap();
        assert_eq!(value["agents"][0]["left"], json!(94));
        assert_eq!(value["agents"][0]["poolTitle"], json!("Claude"));
        assert_eq!(value["agents"][0]["windowSeconds"], json!(604_800));
        assert_eq!(value["uses"][B], json!(3));
    }

    #[test]
    fn uses_rows_drop_malformed() {
        let rows = vec![
            json!({"pubkey": A.to_uppercase(), "uses": 2}).to_string(),
            json!({"pubkey": "zz", "uses": 9}).to_string(),
            "nope".to_string(),
        ];
        let uses = uses_from_rows(&rows);
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[A], 2);
    }
}
