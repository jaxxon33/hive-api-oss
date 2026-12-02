//! JavaScript-compatible time helpers. buzz-ui stores ISO strings and compares
//! them through `Date.parse`; the port keeps strings on disk and parses them
//! the same lenient way.

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// Milliseconds since the epoch, now.
pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// What `ms()` in triage.ts returns for a missing or unparseable instant.
pub const NEG_INF: i64 = i64::MIN;

/// `Date.parse` for the formats that occur here: RFC 3339, the Postgres text
/// form (`2026-09-30 00:10:00+00`) and date-only or zone-less values (UTC).
pub fn parse_ms(value: &str) -> Option<i64> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.timestamp_millis());
    }
    if let Some((date, rest)) = text.split_once(' ') {
        let joined = format!("{date}T{rest}");
        if let Ok(dt) = DateTime::parse_from_rfc3339(&joined) {
            return Some(dt.timestamp_millis());
        }
        for fmt in ["%Y-%m-%dT%H:%M:%S%.f%#z", "%Y-%m-%dT%H:%M:%S%.f%:z"] {
            if let Ok(dt) = DateTime::parse_from_str(&joined, fmt) {
                return Some(dt.timestamp_millis());
            }
        }
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, fmt) {
            return Some(naive.and_utc().timestamp_millis());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|naive| naive.and_utc().timestamp_millis());
    }
    None
}

/// `ms()` from triage.ts: `NEG_INF` when the value is missing or invalid.
pub fn ms(value: Option<&str>) -> i64 {
    value.and_then(parse_ms).unwrap_or(NEG_INF)
}

/// `new Date(ms).toISOString()`: always `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn iso_ms(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_forms_the_relay_and_clients_send() {
        let want = Some(1_790_726_400_000); // 2026-09-30T00:00:00Z
        assert_eq!(parse_ms("2026-09-30T00:00:00Z"), want);
        assert_eq!(parse_ms("2026-09-30T00:00:00+00:00"), want);
        assert_eq!(parse_ms("2026-09-30 00:00:00+00"), want);
        assert_eq!(parse_ms("2026-09-30"), want);
        assert_eq!(parse_ms("2026-09-30T10:00:00+10:00"), want);
        assert_eq!(parse_ms("2026-09-30T00:00:00.123456+00:00"), Some(1_790_726_400_123));
        assert_eq!(parse_ms("never"), None);
        assert_eq!(parse_ms(""), None);
    }

    #[test]
    fn iso_has_milliseconds() {
        assert_eq!(iso_ms(1_790_726_400_000), "2026-09-30T00:00:00.000Z");
    }

    #[test]
    fn missing_is_negative_infinity() {
        assert_eq!(ms(None), NEG_INF);
        assert!(ms(Some("2026-09-30T00:00:00Z")) > NEG_INF);
    }
}
