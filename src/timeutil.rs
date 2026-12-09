//! UTC calendar helpers (no time zone database needed: everything is UTC).

/// Days since 1970-01-01 → (year, month, day). Algorithm by Howard Hinnant.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) → days since 1970-01-01.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` of a unix time (UTC).
pub fn day_string(unix: i64) -> String {
    let (y, m, d) = civil_from_days(unix.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Parses `YYYY-MM-DD` → unix time of 00:00 UTC that day.
pub fn parse_day(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: u32 = s[5..7].parse().ok()?;
    let d: u32 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    // Reject 2026-02-31 and similar.
    (civil_from_days(days) == (y, m, d)).then_some(days * 86_400)
}

/// `YYYYMMDDTHHMMSSZ` (AWS request time).
pub fn amz_timestamp(unix: i64) -> String {
    let (y, m, d) = civil_from_days(unix.div_euclid(86_400));
    let t = unix.rem_euclid(86_400);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", t / 3600, t % 3600 / 60, t % 60)
}

/// Parses `YYYY-MM-DDTHH:MM:SS` followed by `Z` (fractions ignored) → unix time.
pub fn parse_iso_utc(s: &str) -> Option<i64> {
    let day = parse_day(s.get(..10)?)?;
    if s.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let se: i64 = s.get(17..19)?.parse().ok()?;
    if !s.ends_with('Z') || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(day + h * 3600 + mi * 60 + se)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(1_796_799_684), "2026-12-09");
        assert_eq!(day_string(951_782_400), "2000-02-29");
        assert_eq!(parse_day("2026-12-09"), Some(1_796_774_400));
        assert_eq!(parse_day("2000-02-29"), Some(951_782_400));
    }

    #[test]
    fn aws_times() {
        assert_eq!(amz_timestamp(1_369_353_600), "20130524T000000Z");
        assert_eq!(parse_iso_utc("2026-12-09T13:05:07Z"), Some(1_796_774_400 + 13 * 3600 + 5 * 60 + 7));
        assert_eq!(parse_iso_utc("2026-12-09T13:05:07.123Z"), Some(1_796_774_400 + 13 * 3600 + 5 * 60 + 7));
        assert_eq!(parse_iso_utc("2026-12-09 13:05:07"), None);
    }

    #[test]
    fn round_trip_and_rejects_bad_days() {
        for days in -1000..40_000 {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(parse_day("2026-02-31"), None);
        assert_eq!(parse_day("2026-13-01"), None);
        assert_eq!(parse_day("../../etc"), None);
        assert_eq!(parse_day("2026-1-01"), None);
    }
}
