use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the current Unix timestamp in whole seconds.
///
/// Falls back to 0 only if the system clock is set before 1970-01-01.
pub fn unix_now_secs() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_secs()).unwrap_or(i64::MAX)
}

/// Returns the current Unix timestamp as `(seconds, milliseconds)`.
pub fn unix_now_secs_and_millis() -> (i64, u32) {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
    (secs, dur.subsec_millis())
}

/// Formats a UTC Unix timestamp (`secs`, `millis`) as RFC 3339 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_rfc3339_utc(secs: i64, millis: u32) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);

    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z",
        millis = millis.min(999)
    )
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
///
/// Algorithm by Howard Hinnant (`civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_utc_timestamps() {
        assert_eq!(format_rfc3339_utc(0, 0), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T23:59:59.123Z (leap day)
        assert_eq!(
            format_rfc3339_utc(1_709_251_199, 123),
            "2024-02-29T23:59:59.123Z"
        );
        // 2026-12-03T19:00:00.005Z
        assert_eq!(
            format_rfc3339_utc(1_796_324_400, 5),
            "2026-12-03T19:00:00.005Z"
        );
    }
}
