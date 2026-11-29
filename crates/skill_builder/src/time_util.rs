//! Pure-standard-library UTC timestamp formatting (ISO-8601).
//!
//! Avoids external date/time dependencies while staying identical across
//! Windows, macOS, and Linux.

use std::time::{SystemTime, UNIX_EPOCH};

/// Return the current UTC wall-clock time formatted as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_seconds_utc(secs)
}

/// Format a non-negative Unix timestamp (seconds since 1970-01-01T00:00:00Z)
/// as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_unix_seconds_utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

/// Howard Hinnant's exact civil-from-days algorithm for days since 1970-01-01.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_utc_timestamps_exactly() {
        assert_eq!(format_unix_seconds_utc(0), "1970-01-01T00:00:00Z");
        // 2000-02-29T12:34:56Z (leap day)
        assert_eq!(format_unix_seconds_utc(951_827_696), "2000-02-29T12:34:56Z");
        // 2026-01-15T00:00:00Z
        assert_eq!(format_unix_seconds_utc(1_768_435_200), "2026-01-15T00:00:00Z");
    }

    #[test]
    fn utc_timestamp_now_is_valid_iso8601_ascii() {
        let ts = utc_timestamp_now();
        assert_eq!(ts.len(), 20);
        assert!(ts.is_ascii());
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");
    }
}
