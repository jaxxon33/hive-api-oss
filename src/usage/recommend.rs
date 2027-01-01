//! `GET /api/history/recommend`: roster agents ranked by the quota that would
//! otherwise go unused. Whether a pool is blocked follows
//! [`crate::agent_tiles`], so this, the tiles and Dispatch agree.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::history::ReadingStatus;
use super::patterns::{Basis, ProviderSummary, Summary, WindowSummary};
use super::types::{js_number_opt, UsagePayload};
use crate::agent_tiles::{agent_quotas, AgentQuota, SHORT_WINDOW_S};
use crate::jstime::parse_ms;

/// A short window past this is nearly used up.
const NEAR_LIMIT: f64 = 90.0;
/// Less than this going spare is not worth chasing.
const WORTH_USING: f64 = 5.0;

#[derive(Deserialize)]
struct Roster {
    #[serde(default)]
    pools: BTreeMap<String, Pool>,
    #[serde(default)]
    agents: Vec<RosterAgent>,
}

#[derive(Deserialize)]
struct Pool {
    provider: Option<String>,
    label_prefix: Option<String>,
}

#[derive(Deserialize)]
struct RosterAgent {
    pubkey: String,
    #[serde(default)]
    name: String,
    /// Higher goes first among agents that share a pool.
    #[serde(default)]
    prefer: i64,
    /// Work types and how well the agent does them (1 is best).
    fit: Option<BTreeMap<String, Value>>,
}

/// Whether an agent can take work now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Availability {
    /// Has quota.
    Ok,
    /// A local model with no quota. Not checked to be running.
    Free,
    /// Over 90% of a short (5-hour) window.
    NearLimit,
    /// No current reading: none at all, or only one from before a failed refresh.
    Unknown,
    /// Out of quota until `resetsAt`.
    Blocked,
}

/// One ranked agent.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recommendation {
    /// 1 is the best pick.
    pub rank: usize,
    /// Agent name from the roster.
    pub name: String,
    /// Agent pubkey.
    pub pubkey: String,
    /// Pool id. Agents with the same pool spend the same quota.
    pub pool: String,
    /// Whether it can take work now.
    pub status: Availability,
    /// Percent of the pool likely to go unused at the reset; `null` when unknown.
    #[serde(serialize_with = "js_number_opt")]
    pub usable_headroom: Option<f64>,
    /// What `usableHeadroom` rests on.
    pub projection_basis: Option<Basis>,
    /// When the pool resets, or when a blocked one frees up.
    pub resets_at: Option<String>,
    /// Hours until `resetsAt`.
    #[serde(serialize_with = "js_number_opt")]
    pub hours_until_reset: Option<f64>,
    /// Percent used of the short (5-hour) window.
    #[serde(serialize_with = "js_number_opt")]
    pub short_window_used: Option<f64>,
    /// A very small pool: its percentages overstate the room it has.
    pub small_pool: bool,
    /// The numbers come from an older reading.
    pub stale: bool,
    /// Work types from the roster (1 is best); anything missing is not its work.
    pub fit: Option<BTreeMap<String, Value>>,
    /// The ranking in one line.
    pub reason: String,
}

/// An agent the roster keeps out of the ranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotRanked {
    /// Agent name.
    pub name: String,
    /// Agent pubkey.
    pub pubkey: String,
    /// Why.
    pub reason: String,
}

/// The `GET /api/history/recommend` body.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recommendations {
    /// When this was worked out.
    pub generated_at: String,
    /// First snapshot behind the projections.
    pub history_since: Option<String>,
    /// Best first.
    pub agents: Vec<Recommendation>,
    /// Agents whose roster entry lists no work types.
    pub not_ranked: Vec<NotRanked>,
}

/// Rank the agents in `roster` for work starting `now`.
pub fn recommend(roster: &str, usage: &UsagePayload, summary: &Summary, now: i64) -> Recommendations {
    let quotas = agent_quotas(roster, Some(usage), now);
    let roster: Roster = serde_json::from_str(roster).unwrap_or(Roster { pools: BTreeMap::new(), agents: Vec::new() });
    let mut ranked = Vec::new();
    let mut not_ranked = Vec::new();
    for agent in roster.agents {
        let pubkey = agent.pubkey.to_ascii_lowercase();
        let Some(quota) = quotas.iter().find(|q| q.pubkey == pubkey) else { continue };
        if agent.fit.as_ref().is_some_and(BTreeMap::is_empty) {
            let reason = "The roster lists no work for this agent.".to_string();
            not_ranked.push(NotRanked { name: agent.name, pubkey, reason });
            continue;
        }
        let pool = roster.pools.get(&quota.pool);
        let provider = pool
            .and_then(|p| p.provider.as_deref())
            .and_then(|id| summary.providers.iter().find(|provider| provider.id == id));
        let prefix = pool.and_then(|p| p.label_prefix.as_deref()).unwrap_or("");
        let prefer = agent.prefer;
        ranked.push((prefer, assess(agent, pubkey, quota, provider, prefix, now)));
    }
    ranked.sort_by(|(prefer_a, a), (prefer_b, b)| {
        tier(a)
            .cmp(&tier(b))
            .then(b.usable_headroom.unwrap_or(-1.0).total_cmp(&a.usable_headroom.unwrap_or(-1.0)))
            .then(a.hours_until_reset.unwrap_or(f64::MAX).total_cmp(&b.hours_until_reset.unwrap_or(f64::MAX)))
            .then(Reverse(prefer_a).cmp(&Reverse(prefer_b)))
            .then(a.name.cmp(&b.name))
    });
    let agents = ranked.into_iter().zip(1..).map(|((_, agent), rank)| Recommendation { rank, ..agent }).collect();
    Recommendations {
        generated_at: summary.generated_at.clone(),
        history_since: summary.history_since.clone(),
        agents,
        not_ranked,
    }
}

/// Groups of the ranking, best first. Spare quota that will expire comes
/// before a free model, and a free model before quota that will be needed.
fn tier(r: &Recommendation) -> u8 {
    match r.status {
        Availability::Ok if r.usable_headroom.is_some_and(|h| h >= WORTH_USING) && !r.small_pool => 0,
        Availability::Free => 1,
        Availability::Ok => 2,
        Availability::NearLimit => 3,
        Availability::Unknown => 4,
        Availability::Blocked => 5,
    }
}

fn is_short(w: &WindowSummary) -> bool {
    w.window_seconds.is_some_and(|s| s > 0.0 && s <= SHORT_WINDOW_S)
}

fn assess(
    agent: RosterAgent,
    pubkey: String,
    quota: &AgentQuota,
    provider: Option<&ProviderSummary>,
    prefix: &str,
    now: i64,
) -> Recommendation {
    let windows: Vec<&WindowSummary> =
        provider.map(|p| p.windows.iter().filter(|w| w.label.starts_with(prefix)).collect()).unwrap_or_default();
    let short = windows
        .iter()
        .filter(|w| is_short(w))
        .max_by(|a, b| a.used_percent.unwrap_or(-1.0).total_cmp(&b.used_percent.unwrap_or(-1.0)));
    // The long window with the least to spare decides. A pool may only have short ones.
    let least = |short: bool| {
        windows
            .iter()
            .filter(|w| is_short(w) == short)
            .filter_map(|w| w.projected_headroom_at_reset.map(|h| (*w, h)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    };
    let has_long = windows.iter().any(|w| !is_short(w));
    let binding = least(!has_long);
    let short_used = short.and_then(|w| w.used_percent);
    let stale = provider.is_some_and(|p| p.status == ReadingStatus::Stale);
    let status = if quota.free {
        Availability::Free
    } else if quota.blocked {
        Availability::Blocked
    } else if quota.left.is_none() || stale {
        // An old reading can prove a pool was used up until its reset, not that it still has room.
        Availability::Unknown
    } else if short_used.is_some_and(|used| used > NEAR_LIMIT) {
        Availability::NearLimit
    } else {
        Availability::Ok
    };
    let known = matches!(status, Availability::Ok | Availability::NearLimit);
    let resets_at = match status {
        Availability::Blocked => quota.resets_at.clone(),
        _ => binding.and_then(|(w, _)| w.resets_at.clone()).or_else(|| quota.resets_at.clone()),
    };
    let mut r = Recommendation {
        rank: 0,
        name: agent.name,
        pubkey,
        pool: quota.pool.clone(),
        status,
        usable_headroom: binding.map(|(_, h)| h).filter(|_| known),
        projection_basis: binding.and_then(|(w, _)| w.projection_basis).filter(|_| known),
        hours_until_reset: resets_at
            .as_deref()
            .and_then(parse_ms)
            .map(|at| ((at - now) as f64 / 360_000.0).round() / 10.0),
        resets_at,
        short_window_used: short_used,
        small_pool: quota.small,
        stale,
        fit: agent.fit,
        reason: String::new(),
    };
    r.reason = reason(&r, &quota.pool_title, quota.left, short.and_then(|w| w.hours_until_reset));
    r
}

/// "45 min", "7 h" or "3 days".
fn duration(hours: f64) -> String {
    let minutes = (hours * 60.0).round().max(1.0);
    if minutes < 90.0 {
        format!("{minutes} min")
    } else if hours < 48.0 {
        format!("{} h", hours.round())
    } else {
        format!("{} days", (hours / 24.0).round())
    }
}

fn reason(r: &Recommendation, title: &str, left: Option<f64>, short_reset: Option<f64>) -> String {
    let after = |hours: Option<f64>, lead: &str| hours.map(|h| format!("{lead}{}", duration(h))).unwrap_or_default();
    let spare = match (r.usable_headroom, left) {
        (Some(h), _) => {
            let basis = if r.projection_basis == Some(Basis::Pace) { "this window's pace" } else { "the usual burn" };
            format!(
                "about {}% would go unused at the reset{} at {basis}",
                h.round(),
                after(r.hours_until_reset, " in ")
            )
        }
        (None, Some(left)) => format!("{}% left, too early in the window to project", left.round()),
        (None, None) => String::new(),
    };
    let mut text = match r.status {
        Availability::Free => format!("{title}: a local model with no quota; not checked to be running"),
        Availability::Unknown => format!("{title}: no current quota reading"),
        Availability::Blocked => format!("{title}: out of quota{}", after(r.hours_until_reset, ", back in ")),
        Availability::NearLimit => {
            let used = r.short_window_used.unwrap_or(NEAR_LIMIT);
            format!("{title}: 5-hour window at {used}%{}; {spare}", after(short_reset, ", resets in "))
        }
        Availability::Ok => format!("{title}: {spare}"),
    };
    if r.small_pool {
        text.push_str("; very small pool");
    }
    if r.stale {
        text.push_str("; the last refresh failed, so this is an older reading");
    }
    text.push('.');
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jstime::iso_ms;
    use crate::usage::patterns::Patterns;
    use crate::usage::{UsageMetric, UsageProvider, UsageProviderStatus};
    use chrono_tz::Tz;
    use serde_json::json;

    const NOW: i64 = 1_790_726_400_000;
    const FIVE_H: f64 = 18_000.0;
    const WEEK: f64 = 604_800.0;

    /// `(label, used, window seconds, hours until reset)`.
    type Meter = (&'static str, f64, f64, f64);

    fn provider(id: &str, note: &str, meters: &[Meter]) -> UsageProvider {
        let metrics = meters.iter().map(|(label, used, window, hours)| UsageMetric {
            resets_at: Some(iso_ms(NOW + (hours * 3_600_000.0) as i64)),
            window_seconds: Some(*window),
            ..UsageMetric::plain(label, *used, crate::usage::types::MetricUnit::Percent)
        });
        UsageProvider {
            id: id.into(),
            label: id.into(),
            status: UsageProviderStatus::Ok,
            scope: String::new(),
            note: note.into(),
            metrics: metrics.collect(),
        }
    }

    fn key(n: usize) -> String {
        format!("{n:064x}")
    }

    fn run(roster: Value, providers: Vec<UsageProvider>) -> Recommendations {
        let usage = UsagePayload { refreshed_at: iso_ms(NOW), cache_seconds: 300, providers };
        let summary = Patterns::new(Tz::UTC).summary(&usage, NOW);
        recommend(&roster.to_string(), &usage, &summary, NOW)
    }

    #[test]
    fn ranks_spare_quota_first_and_flags_the_rest() {
        let agent = |n: usize, name: &str, pool: &str| json!({"pubkey": key(n), "name": name, "pool": pool});
        let r = run(
            json!({
                "pools": {
                    "some": {"title": "Some", "provider": "some"},
                    "lots": {"title": "Lots", "provider": "lots"},
                    "tiny": {"title": "Tiny", "provider": "lots", "small": true},
                    "none": {"title": "None", "provider": "none"},
                    "near": {"title": "Near", "provider": "near"},
                    "full": {"title": "Full", "provider": "full"},
                    "gone": {"title": "Gone", "provider": "gone"},
                    "local": {"title": "Local"}
                },
                "agents": [
                    agent(1, "Full", "full"), agent(2, "Gone", "gone"), agent(3, "Near", "near"), agent(4, "None", "none"),
                    agent(5, "Local", "local"), agent(6, "Some", "some"), agent(7, "Lots", "lots"), agent(8, "Tiny", "tiny")
                ]
            }),
            vec![
                provider("some", "", &[("5h", 10.0, FIVE_H, 2.0), ("Weekly", 25.0, WEEK, 84.0)]),
                provider("lots", "", &[("Weekly", 10.0, WEEK, 84.0)]),
                provider("none", "", &[("Weekly", 60.0, WEEK, 84.0)]),
                provider("near", "", &[("5h", 93.0, FIVE_H, 0.5), ("Weekly", 10.0, WEEK, 84.0)]),
                provider("full", "", &[("5h", 100.0, FIVE_H, 1.6), ("Weekly", 10.0, WEEK, 84.0)]),
            ],
        );
        let order: Vec<_> = r.agents.iter().map(|a| (a.rank, a.name.as_str(), a.status)).collect();
        assert_eq!(
            order,
            [
                (1, "Lots", Availability::Ok),
                (2, "Some", Availability::Ok),
                (3, "Local", Availability::Free),
                (4, "Tiny", Availability::Ok),
                (5, "None", Availability::Ok),
                (6, "Near", Availability::NearLimit),
                (7, "Gone", Availability::Unknown),
                (8, "Full", Availability::Blocked),
            ]
        );
        let reasons: Vec<_> = r.agents.iter().map(|a| a.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "Lots: about 80% would go unused at the reset in 4 days at this window's pace.",
                "Some: about 50% would go unused at the reset in 4 days at this window's pace.",
                "Local: a local model with no quota; not checked to be running.",
                "Tiny: about 80% would go unused at the reset in 4 days at this window's pace; very small pool.",
                "None: about 0% would go unused at the reset in 4 days at this window's pace.",
                "Near: 5-hour window at 93%, resets in 30 min; about 80% would go unused at the reset in 4 days at this window's pace.",
                "Gone: no current quota reading.",
                "Full: out of quota, back in 2 h.",
            ]
        );
        assert_eq!((r.agents[1].usable_headroom, r.agents[1].short_window_used), (Some(50.0), Some(10.0)));
        assert_eq!((r.agents[7].usable_headroom, r.agents[7].hours_until_reset), (None, Some(1.6)));
    }

    #[test]
    fn short_window_threshold_uses_the_feed_precision() {
        let roster = json!({"pools": {"a": {"provider": "p"}}, "agents": [{"pubkey": key(1), "pool": "a"}]});
        for (used, expected) in [
            (90.0, Availability::Ok),
            (90.04, Availability::NearLimit),
            (94.99, Availability::NearLimit),
            (95.0, Availability::Blocked),
        ] {
            let r = run(roster.clone(), vec![provider("p", "", &[("5h", used, FIVE_H, 0.5)])]);
            assert_eq!(r.agents[0].status, expected);
            assert_eq!(r.agents[0].short_window_used, Some(used));
            if expected == Availability::NearLimit {
                assert!(r.agents[0].reason.contains(&format!("at {used}%")), "{}", r.agents[0].reason);
            }
        }
    }

    #[test]
    fn the_roster_decides_who_is_ranked_and_who_goes_first() {
        let r = run(
            json!({
                "pools": {"a": {"title": "A", "provider": "p", "label_prefix": "A"}},
                "agents": [
                    {"pubkey": key(1), "name": "Second", "pool": "a", "fit": {"code": 1}},
                    {"pubkey": key(2), "name": "First", "pool": "a", "prefer": 1, "fit": {"planning": 1}},
                    {"pubkey": key(3), "name": "Off", "pool": "a", "fit": {}, "_note": "private"},
                    {"pubkey": "not a key", "name": "Broken", "pool": "a"}
                ]
            }),
            // Another pool of the same provider is full; it must not count here.
            vec![provider("p", "", &[("A · Weekly", 10.0, WEEK, 84.0), ("B · 5h", 100.0, FIVE_H, 1.0)])],
        );
        assert_eq!(r.agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["First", "Second"]);
        assert_eq!(r.agents[0].fit, Some(BTreeMap::from([("planning".to_string(), json!(1))])));
        assert_eq!(r.not_ranked.len(), 1);
        assert_eq!(r.not_ranked[0].name, "Off");
        assert!(!serde_json::to_string(&r).expect("json").contains("private"));
    }

    #[test]
    fn an_old_reading_never_recommends_an_agent() {
        const STALE: &str = "n (Showing the last successful reading; the latest refresh failed.)";
        let agent = |n: usize, pool: &str| json!({"pubkey": key(n), "name": pool, "pool": pool});
        let r = run(
            json!({
                "pools": {
                    "old": {"title": "Old", "provider": "old"},
                    "spent": {"title": "Spent", "provider": "spent"},
                    "fresh": {"title": "Fresh", "provider": "fresh"}
                },
                "agents": [agent(1, "old"), agent(2, "spent"), agent(3, "fresh")]
            }),
            vec![
                provider("old", STALE, &[("5h", 92.0, FIVE_H, 1.0), ("Weekly", 5.0, WEEK, 84.0)]),
                provider("spent", STALE, &[("5h", 100.0, FIVE_H, 1.0), ("Weekly", 5.0, WEEK, 84.0)]),
                provider("fresh", "", &[("Weekly", 60.0, WEEK, 84.0)]),
            ],
        );
        let order: Vec<_> = r.agents.iter().map(|a| (a.name.as_str(), a.status, a.usable_headroom, a.stale)).collect();
        assert_eq!(
            order,
            [
                ("fresh", Availability::Ok, Some(0.0), false),
                ("old", Availability::Unknown, None, true),
                ("spent", Availability::Blocked, None, true),
            ]
        );
        assert_eq!(
            r.agents[1].reason,
            "Old: no current quota reading; the last refresh failed, so this is an older reading."
        );
    }

    #[test]
    fn a_new_window_is_not_projected_and_a_bad_roster_is_empty() {
        let roster =
            json!({"pools": {"a": {"title": "A", "provider": "p"}}, "agents": [{"pubkey": key(1), "pool": "a"}]});
        let r = run(roster, vec![provider("p", "", &[("Weekly", 1.0, WEEK, 167.0)])]);
        assert_eq!((r.agents[0].usable_headroom, r.agents[0].status), (None, Availability::Ok));
        assert_eq!(r.agents[0].reason, "A: 99% left, too early in the window to project.");
        assert!(run(json!([]), vec![]).agents.is_empty());
    }
}
