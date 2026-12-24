//! Minimal UTC civil-date math: enough for telemetry `ts` strings, without
//! pulling a date crate into a native binary. The algorithm is Howard Hinnant's civil-days conversion.

/// Days since 1970-01-01 → `(year, month, day)` (proleptic Gregorian).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Unix seconds (+ millis) → RFC 3339 UTC string, e.g. `2026-07-05T13:00:00.123Z`.
/// Matches the ingest worker's `TS_RE` charset.
pub fn iso8601_utc(unix_secs: i64, millis: u32) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let h = secs_of_day / 3600;
    let mi = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

/// Current time as (unix_secs, subsec_millis). Panics never: clock-before-
/// epoch degrades to epoch.
pub fn now_unix() -> (i64, u32) {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_millis()),
        Err(_) => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_match_known_day_numbers() {
        for (days, date) in [
            (0, (1970, 1, 1)),
            (1, (1970, 1, 2)),
            (-1, (1969, 12, 31)),
            (11_016, (2000, 2, 29)),
            (20_639, (2026, 7, 5)),
            (20_818, (2026, 12, 31)),
        ] {
            assert_eq!(civil_from_days(days), date);
        }
    }

    #[test]
    fn iso_format_matches_ingest_charset() {
        let ts = iso8601_utc(20_639 * 86_400 + 13 * 3600 + 62, 123);
        assert_eq!(ts, "2026-07-05T13:01:02.123Z");
        // The ingest worker's TS_RE: ^[0-9TZ:.+-]{1,40}$
        assert!(
            ts.len() <= 40
                && ts
                    .chars()
                    .all(|c| c.is_ascii_digit() || "TZ:.+-".contains(c))
        );
    }
}
