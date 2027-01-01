//! What the quota history shows: how fast each window burns at each hour of
//! the day, how full it usually is when it resets, and what will be left at
//! the next reset. Plain arithmetic over [`super::history`].

use std::collections::BTreeMap;

use chrono::{TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::Serialize;

use super::history::{ReadingStatus, Snapshot};
use super::types::*;
use crate::jstime::{iso_ms, parse_ms};

const HOUR_MS: i64 = 3_600_000;
/// Readings further apart than this say nothing about which hour the use was in.
const MAX_GAP_MS: i64 = 45 * 60_000;
/// A window that reached this was full.
const FULL: f64 = 100.0;
/// Watched time needed before the usual burn beats the current window's pace.
const ENOUGH_MS: i64 = 24 * HOUR_MS;
/// Share of a window that must pass before its own pace says anything.
const PACE_AFTER: f64 = 0.05;

/// One percent meter, followed from snapshot to snapshot.
#[derive(Debug, Clone, Default)]
struct WindowPattern {
    burned: [f64; 24],
    watched_ms: [i64; 24],
    /// Percent used at each reset that was seen.
    at_reset: Vec<f64>,
    last: Option<Reading>,
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    at: i64,
    used: f64,
    highest: f64,
    resets_at: Option<i64>,
}

impl WindowPattern {
    fn add(&mut self, tz: Tz, at: i64, used: f64, resets_at: Option<i64>, window_ms: Option<f64>) {
        let mut highest = used;
        if let Some(last) = self.last {
            if at <= last.at {
                return;
            }
            let ended = ended(&last, at, used, resets_at, window_ms);
            let burned = match ended {
                Some(end) => {
                    // Only a reading from just before the reset says how full the window got.
                    if window_ms.is_some_and(|w| (end - last.at) as f64 <= w / 10.0) {
                        self.at_reset.push(last.highest);
                    }
                    used
                }
                None => {
                    highest = highest.max(last.highest);
                    (used - last.used).max(0.0)
                }
            };
            let gap = at - last.at;
            if gap <= MAX_GAP_MS {
                let hour = hour_of(tz, last.at + gap / 2);
                self.burned[hour] += burned;
                self.watched_ms[hour] += gap;
            }
        }
        self.last = Some(Reading { at, used, highest, resets_at });
    }

    fn watched(&self) -> i64 {
        self.watched_ms.iter().sum()
    }

    /// Average percent per hour.
    fn average(&self) -> Option<f64> {
        let watched = self.watched();
        (watched > 0).then(|| self.burned.iter().sum::<f64>() / hours(watched))
    }

    /// Average percent per hour at this hour of the day, once it was watched for an hour.
    fn at_hour(&self, hour: usize) -> Option<f64> {
        (self.watched_ms[hour] >= HOUR_MS).then(|| self.burned[hour] / hours(self.watched_ms[hour]))
    }

    /// Percent the usual burn would add between `from` and `to`.
    fn expected(&self, tz: Tz, from: i64, to: i64) -> f64 {
        let average = self.average().unwrap_or(0.0);
        let mut total = 0.0;
        let mut at = from;
        while at < to {
            let next = ((at.div_euclid(HOUR_MS) + 1) * HOUR_MS).min(to);
            total += self.at_hour(hour_of(tz, at + (next - at) / 2)).unwrap_or(average) * hours(next - at);
            at = next;
        }
        total
    }
}

/// When the window behind `last` ended, if it did by `at`.
fn ended(last: &Reading, at: i64, used: f64, resets_at: Option<i64>, window_ms: Option<f64>) -> Option<i64> {
    if let Some(reset) = last.resets_at.filter(|reset| *reset <= at) {
        return Some(reset);
    }
    // An early reset (a banked one, say). An unused window's reset time can
    // slide forward on its own, so the use must drop too.
    let moved =
        matches!((last.resets_at, resets_at, window_ms), (Some(a), Some(b), Some(w)) if (b - a) as f64 > w / 2.0);
    let fell = last.used - used >= 2.0 && used <= last.used / 2.0;
    (fell || (moved && used < last.used)).then_some(at)
}

fn hours(ms: i64) -> f64 {
    ms as f64 / HOUR_MS as f64
}

fn hour_of(tz: Tz, ms: i64) -> usize {
    Utc.timestamp_millis_opt(ms).single().map_or(0, |t| t.with_timezone(&tz).hour() as usize)
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10_f64.powi(places);
    (value * scale).round() / scale
}

fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[middle]),
        _ => Some((sorted[middle - 1] + sorted[middle]) / 2.0),
    }
}

/// Everything learned from the history file.
#[derive(Debug, Clone)]
pub struct Patterns {
    tz: Tz,
    /// Snapshots read.
    pub snapshots: usize,
    since: Option<i64>,
    windows: BTreeMap<(String, String), WindowPattern>,
}

impl Patterns {
    /// Nothing learned yet; hours of the day will be in `tz`.
    pub fn new(tz: Tz) -> Self {
        Self { tz, snapshots: 0, since: None, windows: BTreeMap::new() }
    }

    /// Learn from the next snapshot, oldest first.
    pub fn add(&mut self, at: i64, snapshot: &Snapshot) {
        self.snapshots += 1;
        self.since.get_or_insert(at);
        for provider in snapshot.providers.iter().filter(|p| p.status == ReadingStatus::Ok) {
            for m in provider.metrics.iter().filter(|m| m.unit == MetricUnit::Percent) {
                let key = (provider.id.clone(), m.label.clone());
                let resets_at = m.resets_at.as_deref().and_then(parse_ms);
                // A cached metric can persist for several snapshots after its reset.
                // Keep the last valid baseline until the next live window arrives.
                if resets_at.is_some_and(|reset| reset <= at) {
                    continue;
                }
                let window_ms = m.window_seconds.map(|s| s * 1000.0);
                self.windows.entry(key).or_default().add(self.tz, at, m.value, resets_at, window_ms);
            }
        }
    }

    /// The `/api/history/summary` body: `now`'s reading beside what is usual.
    pub fn summary(&self, usage: &UsagePayload, now: i64) -> Summary {
        Summary {
            generated_at: iso_ms(now),
            timezone: self.tz.name().to_string(),
            history_since: self.since.map(iso_ms),
            snapshots: self.snapshots,
            providers: usage
                .providers
                .iter()
                .map(|p| ProviderSummary {
                    id: p.id.clone(),
                    label: p.label.clone(),
                    status: ReadingStatus::from(p),
                    windows: p.percent_totals().into_iter().map(|m| self.window(&p.id, m, now)).collect(),
                })
                .collect(),
        }
    }

    fn window(&self, provider: &str, m: &UsageMetric, now: i64) -> WindowSummary {
        let unknown = WindowPattern::default();
        let pattern = self.windows.get(&(provider.to_string(), m.label.clone())).unwrap_or(&unknown);
        let reset = m.resets_at.as_deref().and_then(parse_ms);
        // A cached reading can outlive its reset. It no longer says what is used.
        let expired = reset.is_some_and(|at| at <= now);
        let reset = reset.filter(|_| !expired);
        let used = (!expired).then_some(m.value);
        let (projected, basis) = match used.zip(reset) {
            Some((used, reset)) => self.project(pattern, used, reset, m.window_seconds, now),
            None => (None, None),
        };
        let full = pattern.at_reset.iter().filter(|used| **used >= FULL).count();
        WindowSummary {
            label: m.label.clone(),
            window_seconds: m.window_seconds,
            used_percent: used,
            resets_at: reset.map(iso_ms),
            hours_until_reset: reset.map(|at| round(hours(at - now), 1)),
            projected_used_at_reset: projected.map(|v| round(v.min(100.0), 1)),
            projected_headroom_at_reset: projected.map(|v| round((100.0 - v).max(0.0), 1)),
            projection_basis: basis,
            burn_per_hour: pattern.average().map(|v| round(v, 2)),
            burn_per_hour_by_hour: (0..24).map(|h| pattern.at_hour(h).map(|v| round(v, 2))).collect(),
            hours_watched: round(hours(pattern.watched()), 1),
            resets_seen: pattern.at_reset.len(),
            typical_used_at_reset: median(&pattern.at_reset).map(|v| round(v, 1)),
            times_full: full,
            full_share: (!pattern.at_reset.is_empty()).then(|| round(full as f64 / pattern.at_reset.len() as f64, 2)),
        }
    }

    /// Percent used at `reset` if the burn stays usual (not capped at 100).
    fn project(
        &self,
        pattern: &WindowPattern,
        used: f64,
        reset: i64,
        window_seconds: Option<f64>,
        now: i64,
    ) -> (Option<f64>, Option<Basis>) {
        if pattern.watched() >= ENOUGH_MS {
            return (Some(used + pattern.expected(self.tz, now, reset)), Some(Basis::History));
        }
        let Some(window_ms) = window_seconds.filter(|s| *s > 0.0).map(|s| s * 1000.0) else { return (None, None) };
        let left = (reset - now) as f64;
        let elapsed = window_ms - left;
        if elapsed < window_ms * PACE_AFTER {
            return (None, None);
        }
        (Some(used + used / elapsed * left), Some(Basis::Pace))
    }
}

/// What a projection rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Basis {
    /// The usual burn at each hour until the reset.
    History,
    /// Less than a day of history: this window's own pace so far.
    Pace,
}

/// The `GET /api/history/summary` body.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// When this was worked out.
    pub generated_at: String,
    /// Time zone of the hours in `burnPerHourByHour`.
    pub timezone: String,
    /// First snapshot.
    pub history_since: Option<String>,
    /// Snapshots read.
    pub snapshots: usize,
    /// Providers, in feed order.
    pub providers: Vec<ProviderSummary>,
}

/// One provider's percent windows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderSummary {
    /// Provider id.
    pub id: String,
    /// Label.
    pub label: String,
    /// `stale` means the numbers for now are an older reading.
    pub status: ReadingStatus,
    /// Windows. A share of another window ("Weekly · Chat") is left out.
    pub windows: Vec<WindowSummary>,
}

/// One percent window: now, the projection, and what is usual.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSummary {
    /// Label.
    pub label: String,
    /// Window length in seconds.
    #[serde(serialize_with = "js_number_opt")]
    pub window_seconds: Option<f64>,
    /// Percent used now; `null` when the reading is from before the last reset.
    #[serde(serialize_with = "js_number_opt")]
    pub used_percent: Option<f64>,
    /// Next reset. `null` for a window that has not started.
    pub resets_at: Option<String>,
    /// Hours until the next reset.
    #[serde(serialize_with = "js_number_opt")]
    pub hours_until_reset: Option<f64>,
    /// Percent likely used at the next reset.
    #[serde(serialize_with = "js_number_opt")]
    pub projected_used_at_reset: Option<f64>,
    /// Percent likely to go unused at the next reset.
    #[serde(serialize_with = "js_number_opt")]
    pub projected_headroom_at_reset: Option<f64>,
    /// What the projection rests on.
    pub projection_basis: Option<Basis>,
    /// Average percent used per hour, over all hours.
    #[serde(serialize_with = "js_number_opt")]
    pub burn_per_hour: Option<f64>,
    /// The same for each hour of the day, from midnight; `null` until an hour of data.
    pub burn_per_hour_by_hour: Vec<Option<f64>>,
    /// Hours of history behind the averages.
    #[serde(serialize_with = "js_number")]
    pub hours_watched: f64,
    /// Resets seen.
    pub resets_seen: usize,
    /// Median percent used when the window reset.
    #[serde(serialize_with = "js_number_opt")]
    pub typical_used_at_reset: Option<f64>,
    /// How many of those windows reached 100%.
    pub times_full: usize,
    /// `timesFull` as a share of `resetsSeen` (0 to 1).
    #[serde(serialize_with = "js_number_opt")]
    pub full_share: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::history::{MetricReading, ProviderReading};

    /// Midnight UTC.
    const T0: i64 = 1_790_726_400_000;
    const TEN_MIN: i64 = 600_000;
    const FIVE_H: f64 = 18_000.0;
    const WEEK: f64 = 604_800.0;

    fn shot(at: i64, label: &str, used: f64, resets_at: Option<i64>, window: f64) -> Snapshot {
        Snapshot {
            at: iso_ms(at),
            providers: vec![ProviderReading {
                id: "p".into(),
                status: ReadingStatus::Ok,
                metrics: vec![MetricReading {
                    label: label.into(),
                    value: used,
                    unit: MetricUnit::Percent,
                    resets_at: resets_at.map(iso_ms),
                    window_seconds: Some(window),
                }],
            }],
        }
    }

    fn learn(tz: Tz, shots: impl IntoIterator<Item = (i64, f64, Option<i64>)>, window: f64) -> Patterns {
        let mut patterns = Patterns::new(tz);
        for (at, used, reset) in shots {
            patterns.add(at, &shot(at, "W", used, reset, window));
        }
        patterns
    }

    fn now_window(patterns: &Patterns, used: f64, resets_at: Option<i64>, window: f64, now: i64) -> WindowSummary {
        let usage = UsagePayload {
            refreshed_at: iso_ms(now),
            cache_seconds: 300,
            providers: vec![UsageProvider {
                id: "p".into(),
                label: "P".into(),
                status: UsageProviderStatus::Ok,
                scope: String::new(),
                note: String::new(),
                metrics: vec![UsageMetric {
                    label: "W".into(),
                    value: used,
                    unit: MetricUnit::Percent,
                    resets_at: resets_at.map(iso_ms),
                    starts_at: None,
                    window_seconds: Some(window),
                }],
            }],
        };
        patterns.summary(&usage, now).providers.remove(0).windows.remove(0)
    }

    /// Two days in which 6% an hour burns from 09:00 to 11:00 UTC and nothing else.
    fn two_mornings(tz: Tz) -> Patterns {
        let mut used = 0.0;
        let shots: Vec<_> = (0..=288)
            .map(|i| {
                let at = T0 + i * TEN_MIN;
                let minutes = (i * 10) % 1440;
                if i > 0 && minutes > 540 && minutes <= 660 {
                    used += 1.0;
                }
                (at, used, Some(T0 + 7 * 24 * HOUR_MS))
            })
            .collect();
        learn(tz, shots, WEEK)
    }

    #[test]
    fn burn_is_averaged_by_hour_of_day() {
        let now = T0 + 48 * HOUR_MS;
        let w = now_window(&two_mornings(Tz::UTC), 24.0, Some(T0 + 7 * 24 * HOUR_MS), WEEK, now);
        assert_eq!(w.hours_watched, 48.0);
        assert_eq!(w.burn_per_hour, Some(0.5));
        assert_eq!((w.burn_per_hour_by_hour[9], w.burn_per_hour_by_hour[10]), (Some(6.0), Some(6.0)));
        assert_eq!((w.burn_per_hour_by_hour[8], w.burn_per_hour_by_hour[11]), (Some(0.0), Some(0.0)));
        let sydney = now_window(&two_mornings(Tz::Australia__Sydney), 24.0, None, WEEK, now);
        assert_eq!((sydney.burn_per_hour_by_hour[19], sydney.burn_per_hour_by_hour[9]), (Some(6.0), Some(0.0)));
    }

    #[test]
    fn the_projection_uses_the_hours_left_not_the_average() {
        let patterns = two_mornings(Tz::UTC);
        let now = T0 + 48 * HOUR_MS;
        // Midnight to 09:00 is always quiet, though the average would add 4.5%.
        let quiet = now_window(&patterns, 24.0, Some(now + 9 * HOUR_MS), WEEK, now);
        assert_eq!((quiet.projected_used_at_reset, quiet.projected_headroom_at_reset), (Some(24.0), Some(76.0)));
        assert_eq!(quiet.projection_basis, Some(Basis::History));
        let busy = now_window(&patterns, 24.0, Some(now + 10 * HOUR_MS + HOUR_MS / 2), WEEK, now);
        assert_eq!(busy.projected_used_at_reset, Some(33.0));
        let over = now_window(&patterns, 95.0, Some(now + 12 * HOUR_MS), WEEK, now);
        assert_eq!((over.projected_used_at_reset, over.projected_headroom_at_reset), (Some(100.0), Some(0.0)));
    }

    #[test]
    fn little_history_falls_back_to_the_windows_own_pace() {
        let patterns = Patterns::new(Tz::UTC);
        let half = now_window(&patterns, 20.0, Some(T0 + 84 * HOUR_MS), WEEK, T0);
        assert_eq!((half.projected_used_at_reset, half.projection_basis), (Some(40.0), Some(Basis::Pace)));
        let just_started = now_window(&patterns, 1.0, Some(T0 + 167 * HOUR_MS), WEEK, T0);
        assert_eq!((just_started.projected_headroom_at_reset, just_started.projection_basis), (None, None));
        let not_started = now_window(&patterns, 0.0, None, FIVE_H, T0);
        assert_eq!((not_started.used_percent, not_started.hours_until_reset), (Some(0.0), None));
        let expired = now_window(&patterns, 80.0, Some(T0 - 1), FIVE_H, T0);
        assert_eq!((expired.used_percent, expired.resets_at), (None, None));
    }

    #[test]
    fn repeated_expired_metrics_do_not_inflate_resets_or_burn() {
        let shots = (-1..=2).map(|i| (T0 + i * TEN_MIN, 100.0, Some(T0)));
        let mut patterns = learn(Tz::UTC, shots, FIVE_H);
        let cached = now_window(&patterns, 100.0, Some(T0), FIVE_H, T0 + 2 * TEN_MIN);
        assert_eq!((cached.resets_seen, cached.times_full, cached.burn_per_hour), (0, 0, None));

        let fresh = T0 + 3 * TEN_MIN;
        let reset = Some(T0 + 5 * HOUR_MS);
        patterns.add(fresh, &shot(fresh, "W", 2.0, reset, FIVE_H));
        let w = now_window(&patterns, 2.0, reset, FIVE_H, fresh);
        assert_eq!((w.resets_seen, w.times_full), (1, 1));
        assert_eq!(w.burn_per_hour, Some(3.0));
    }

    #[test]
    fn resets_record_how_full_the_window_got() {
        let reset = |n: i64| Some(T0 + n * 5 * HOUR_MS);
        let mut shots = Vec::new();
        for (n, peak) in [(1, 100.0), (2, 40.0), (3, 60.0)] {
            for i in 0..30 {
                let at = T0 + (n - 1) * 5 * HOUR_MS + i * TEN_MIN + 1;
                shots.push((at, peak * (i as f64 / 25.0).min(1.0), reset(n)));
            }
        }
        shots.push((T0 + 15 * HOUR_MS + 1, 0.0, None));
        let w = now_window(&learn(Tz::UTC, shots, FIVE_H), 0.0, None, FIVE_H, T0 + 16 * HOUR_MS);
        assert_eq!((w.resets_seen, w.typical_used_at_reset), (3, Some(60.0)));
        assert_eq!((w.times_full, w.full_share), (1, Some(0.33)));
        // 200% burned over 15 hours: a reset is not negative use.
        assert_eq!(w.burn_per_hour, Some(13.33));
    }

    #[test]
    fn only_a_reading_of_100_counts_as_full() {
        let full = |peak: f64| {
            let shots = vec![(T0 - TEN_MIN, peak, Some(T0)), (T0 + 1, 0.0, None)];
            let w = now_window(&learn(Tz::UTC, shots, FIVE_H), 0.0, None, FIVE_H, T0 + 1);
            (w.resets_seen, w.times_full)
        };
        assert_eq!((full(99.5), full(99.99), full(100.0)), ((1, 0), (1, 0), (1, 1)));
    }

    #[test]
    fn an_early_reset_counts_but_a_sliding_or_corrected_reading_does_not() {
        let at = |i: i64| T0 + i * TEN_MIN;
        let full = |shots: Vec<_>| now_window(&learn(Tz::UTC, shots, FIVE_H), 0.0, None, FIVE_H, at(9)).resets_seen;
        let slot = Some(T0 + 4 * HOUR_MS);
        assert_eq!(full(vec![(at(0), 80.0, slot), (at(1), 0.0, Some(at(1) + 5 * HOUR_MS))]), 1);
        assert_eq!(full((0..5).map(|i| (at(i), 0.0, Some(at(i) + 5 * HOUR_MS))).collect()), 0);
        assert_eq!(full(vec![(at(0), 57.0, slot), (at(1), 56.0, slot)]), 0);
    }

    #[test]
    fn a_long_gap_hides_the_hour_and_the_peak() {
        // Off from 1 h into the window until after its reset.
        let shots = vec![(T0, 10.0, Some(T0 + 5 * HOUR_MS)), (T0 + 6 * HOUR_MS, 3.0, Some(T0 + 10 * HOUR_MS))];
        let w = now_window(&learn(Tz::UTC, shots, FIVE_H), 3.0, None, FIVE_H, T0 + 6 * HOUR_MS);
        assert_eq!((w.resets_seen, w.hours_watched, w.burn_per_hour), (0, 0.0, None));
    }
}
