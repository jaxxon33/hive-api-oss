//! Snooze presets resolved to instants (9am Melbourne for day presets).

use chrono::{Datelike, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;

use super::model::SnoozePreset;
use crate::jstime::iso_ms;

/// The zone day presets are resolved in.
pub const MELBOURNE_TZ: &str = "Australia/Melbourne";

/// UTC instant (ms) of a wall-clock hour on a calendar day in `tz`.
pub fn zoned_wall_time(year: i32, month: u32, day: u32, hour: u32, tz: Tz) -> Option<i64> {
    let naive = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, 0, 0)?;
    // Earliest for an ambiguous (DST end) hour, like the JS fixed-point loop.
    let local = tz.from_local_datetime(&naive).earliest()?;
    Some(local.with_timezone(&Utc).timestamp_millis())
}

/// Resolve a preset to an ISO instant, or `"pool"`.
pub fn snooze_until(preset: SnoozePreset, now: i64, tz: Tz) -> String {
    match preset {
        SnoozePreset::Pool => "pool".to_string(),
        SnoozePreset::OneHour => iso_ms(now + 3_600_000),
        SnoozePreset::Tomorrow | SnoozePreset::Monday => {
            let Some(instant) = Utc.timestamp_millis_opt(now).single() else {
                return iso_ms(now + 3_600_000);
            };
            let today = instant.with_timezone(&tz);
            let weekday = i64::from(today.weekday().num_days_from_sunday());
            // Monday: the next Monday strictly after today (a week out on a Monday).
            let monday = match (8 - weekday) % 7 {
                0 => 7,
                days => days,
            };
            let add_days = if preset == SnoozePreset::Tomorrow { 1 } else { monday };
            let target = today.date_naive() + Duration::days(add_days);
            match zoned_wall_time(target.year(), target.month(), target.day(), 9, tz) {
                Some(ms) => iso_ms(ms),
                None => iso_ms(now + 3_600_000),
            }
        }
    }
}

/// The Melbourne zone.
pub fn melbourne() -> Tz {
    chrono_tz::Australia::Melbourne
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).single().map(|dt| dt.timestamp_millis()).unwrap_or_default()
    }

    #[test]
    fn zoned_wall_time_handles_aest_and_aedt() {
        let tz = melbourne();
        assert_eq!(iso_ms(zoned_wall_time(2026, 7, 1, 9, tz).unwrap_or_default()), "2026-06-30T23:00:00.000Z");
        assert_eq!(iso_ms(zoned_wall_time(2026, 12, 1, 9, tz).unwrap_or_default()), "2026-11-30T22:00:00.000Z");
    }

    #[test]
    fn presets_resolve_to_9am_melbourne() {
        let tz = melbourne();
        // Wed 30 Sep 2026 11:00 Melbourne (AEST, UTC+10) = 01:00Z.
        let now = utc(2026, 9, 30, 1, 0);
        assert_eq!(snooze_until(SnoozePreset::OneHour, now, tz), "2026-09-30T02:00:00.000Z");
        assert_eq!(snooze_until(SnoozePreset::Tomorrow, now, tz), "2026-09-30T23:00:00.000Z");
        // Mon 5 Oct 2026: DST starts Sun 4 Oct, so 9am AEDT = 22:00Z on the 4th.
        assert_eq!(snooze_until(SnoozePreset::Monday, now, tz), "2026-10-04T22:00:00.000Z");
        assert_eq!(snooze_until(SnoozePreset::Pool, now, tz), "pool");
        // On a Monday, "monday" means next week's.
        let monday = utc(2026, 10, 4, 23, 0); // Mon 5 Oct 10:00 AEDT
        assert_eq!(snooze_until(SnoozePreset::Monday, monday, tz), "2026-10-11T22:00:00.000Z");
    }
}
