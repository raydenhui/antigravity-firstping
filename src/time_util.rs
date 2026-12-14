use std::time::{SystemTime, UNIX_EPOCH};

pub const SECONDS_PER_MINUTE: i64 = 60;
pub const SECONDS_PER_HOUR: i64 = 3_600;
pub const SECONDS_PER_DAY: i64 = 86_400;
pub const SECONDS_PER_WEEK: i64 = 604_800;

pub fn now_unix_secs() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

pub fn now_unix_millis() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i128,
        Err(e) => -(e.duration().as_millis() as i128),
    }
}

/// Howard Hinnant's civil-from-days / days-from-civil algorithm (UTC proleptic Gregorian).
/// Returns days since 1970-01-01.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let m = month as i64;
    let d = day as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Converts days since 1970-01-01 to (year, month [1..=12], day [1..=31]).
pub fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parses an RFC 3339 / ISO-8601 timestamp into UTC Unix epoch seconds.
/// Supports: `YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM|+HHMM|-HHMM)`.
pub fn parse_rfc3339_utc(input: &str) -> Result<i64, String> {
    let s = input.trim();
    if s.len() < 20 {
        return Err(format!("timestamp too short: '{}'", s));
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(format!("invalid date separators in '{}'", s));
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') {
        return Err(format!("invalid date/time separator in '{}'", s));
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return Err(format!("invalid time separators in '{}'", s));
    }

    let year: i64 = s[0..4]
        .parse()
        .map_err(|_| format!("invalid year in '{}'", s))?;
    let month: u32 = s[5..7]
        .parse()
        .map_err(|_| format!("invalid month in '{}'", s))?;
    let day: u32 = s[8..10]
        .parse()
        .map_err(|_| format!("invalid day in '{}'", s))?;
    let hour: i64 = s[11..13]
        .parse()
        .map_err(|_| format!("invalid hour in '{}'", s))?;
    let minute: i64 = s[14..16]
        .parse()
        .map_err(|_| format!("invalid minute in '{}'", s))?;
    let second: i64 = s[17..19]
        .parse()
        .map_err(|_| format!("invalid second in '{}'", s))?;

    if !(1..=12).contains(&month) {
        return Err(format!("month out of range in '{}'", s));
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err(format!("day out of range in '{}'", s));
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return Err(format!("time out of range in '{}'", s));
    }

    let mut pos = 19;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == frac_start {
            return Err(format!("empty fractional seconds in '{}'", s));
        }
    }

    let tz = &s[pos..];
    let offset_secs: i64 = if tz.eq_ignore_ascii_case("Z") {
        0
    } else if tz.starts_with('+') || tz.starts_with('-') {
        let sign: i64 = if tz.starts_with('+') { 1 } else { -1 };
        let rest = &tz[1..];
        let (oh, om): (i64, i64) = if rest.len() == 5 && &rest[2..3] == ":" {
            (
                rest[0..2]
                    .parse()
                    .map_err(|_| format!("invalid tz hour in '{}'", s))?,
                rest[3..5]
                    .parse()
                    .map_err(|_| format!("invalid tz min in '{}'", s))?,
            )
        } else if rest.len() == 4 {
            (
                rest[0..2]
                    .parse()
                    .map_err(|_| format!("invalid tz hour in '{}'", s))?,
                rest[2..4]
                    .parse()
                    .map_err(|_| format!("invalid tz min in '{}'", s))?,
            )
        } else {
            return Err(format!("invalid timezone offset '{}' in '{}'", tz, s));
        };
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return Err(format!("timezone offset out of range in '{}'", s));
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return Err(format!("missing timezone suffix in '{}'", s));
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days * SECONDS_PER_DAY + hour * 3600 + minute * 60 + second;
    Ok(local_secs - offset_secs)
}

pub fn format_rfc3339_utc(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(SECONDS_PER_DAY);
    let rem = epoch_secs.rem_euclid(SECONDS_PER_DAY);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

/// Parses human-readable countdown text such as `"6d 23h 58m"`, `"5h 12m 3s"`, `"45m"`, `"300s"`.
pub fn parse_relative_duration_secs(input: &str) -> Option<i64> {
    let lower = input.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    let mut total: i64 = 0;
    let mut matched = false;

    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let val: i64 = lower[num_start..i].parse().ok()?;
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &lower[unit_start..i];
        let mult = match unit {
            "w" | "wk" | "wks" | "week" | "weeks" => SECONDS_PER_WEEK,
            "d" | "day" | "days" => SECONDS_PER_DAY,
            "h" | "hr" | "hrs" | "hour" | "hours" => SECONDS_PER_HOUR,
            "m" | "min" | "mins" | "minute" | "minutes" => SECONDS_PER_MINUTE,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => continue,
        };
        total = total.saturating_add(val.saturating_mul(mult));
        matched = true;
    }

    if matched {
        Some(total)
    } else {
        None
    }
}

pub fn format_duration_human(secs: i64) -> String {
    if secs == 0 {
        return "0s".to_string();
    }
    let sign = if secs < 0 { "-" } else { "" };
    let mut rem = secs.unsigned_abs();
    let days = rem / 86_400;
    rem %= 86_400;
    let hours = rem / 3_600;
    rem %= 3_600;
    let mins = rem / 60;
    let s = rem % 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{}d", days));
    }
    if hours > 0 {
        parts.push(format!("{}h", hours));
    }
    if mins > 0 {
        parts.push(format!("{}m", mins));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{}s", s));
    }
    format!("{}{}", sign, parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_rfc3339_utc() {
        let ts = "2026-07-06T07:50:32Z";
        let epoch = parse_rfc3339_utc(ts).expect("parse utc");
        assert_eq!(format_rfc3339_utc(epoch), ts);

        // 2026-12-14T08:00:00-08:00 == 2026-12-14T16:00:00Z
        let off = parse_rfc3339_utc("2026-12-14T08:00:00.123-08:00").expect("parse offset");
        assert_eq!(format_rfc3339_utc(off), "2026-12-14T16:00:00Z");

        // Epoch origin check
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn validates_leap_years_and_invalid_dates() {
        assert!(parse_rfc3339_utc("2024-02-29T12:00:00Z").is_ok());
        assert!(parse_rfc3339_utc("2025-02-29T12:00:00Z").is_err());
        assert!(parse_rfc3339_utc("2000-02-29T12:00:00Z").is_ok());
        assert!(parse_rfc3339_utc("2100-02-29T12:00:00Z").is_err());
        assert!(parse_rfc3339_utc("2026-12-14T12:00:00").is_err()); // no tz
    }

    #[test]
    fn parses_and_formats_relative_durations() {
        assert_eq!(
            parse_relative_duration_secs("6d 23h 58m 12s"),
            Some(6 * 86400 + 23 * 3600 + 58 * 60 + 12)
        );
        assert_eq!(parse_relative_duration_secs("5h30m"), Some(5 * 3600 + 1800));
        assert_eq!(parse_relative_duration_secs("1 week"), Some(604_800));
        assert_eq!(parse_relative_duration_secs("no numbers"), None);

        assert_eq!(
            format_duration_human(6 * 86400 + 23 * 3600 + 58 * 60 + 12),
            "6d 23h 58m 12s"
        );
        assert_eq!(format_duration_human(0), "0s");
        assert_eq!(format_duration_human(-45), "-45s");
    }
}
