//! Values of `size:`, `len:`/`depth:` and `dm:`/`dc:`: a value, a comparison (`>`, `>=`, `<`, `<=`, `=`) or a
//! range (`a..b`). Dates are local calendar days, months or years, or words such as `today` and `lastweek`.

/// Inclusive byte range.
pub fn parse_size_range(v: &str) -> Option<(u64, u64)> {
    let v = v.trim().to_ascii_lowercase();
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    let named = match v.as_str() {
        "empty" => Some((0, 0)),
        "tiny" => Some((1, 10 * KB)),
        "small" => Some((10 * KB + 1, 100 * KB)),
        "medium" => Some((100 * KB + 1, MB)),
        "large" => Some((MB + 1, 16 * MB)),
        "huge" => Some((16 * MB + 1, 128 * MB)),
        "gigantic" => Some((128 * MB + 1, u64::MAX)),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    range(&v, parse_size)
}

/// Inclusive integer range (name length, depth).
pub fn parse_number_range(v: &str) -> Option<(u64, u64)> {
    range(v.trim(), |s| s.trim().parse::<u64>().ok())
}

fn range(v: &str, one: impl Fn(&str) -> Option<u64>) -> Option<(u64, u64)> {
    if let Some((a, b)) = v.split_once("..") {
        let lo = if a.trim().is_empty() { 0 } else { one(a)? };
        let hi = if b.trim().is_empty() { u64::MAX } else { one(b)? };
        return (lo <= hi).then_some((lo, hi));
    }
    let (op, rest) = split_op(v);
    let x = one(rest)?;
    Some(match op {
        ">" => (x.checked_add(1)?, u64::MAX),
        ">=" => (x, u64::MAX),
        "<" => (0, x.checked_sub(1)?),
        "<=" => (0, x),
        _ => (x, x),
    })
}

fn split_op(v: &str) -> (&str, &str) {
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = v.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", v)
}

/// `1.5mb`, `200`, `4 gb` (binary units).
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let mult: u64 = match unit.trim() {
        "" | "b" | "bytes" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    let v = num * mult as f64;
    (v.is_finite() && v >= 0.0 && v < u64::MAX as f64).then_some(v.round() as u64)
}

/// What "now" is, and how local dates become FILETIMEs (the clock of this PC, or a fixed one in tests).
pub struct Clock {
    pub today: (i64, u32, u32),
    /// Current time as FILETIME (UTC).
    pub now: u64,
    /// 0 = Monday ... 6 = Sunday.
    pub first_day_of_week: u32,
    /// 0 = M/D/Y, 1 = D/M/Y, 2 = Y/M/D.
    pub date_order: u8,
    /// Local midnight of a date, as FILETIME (UTC).
    pub midnight: fn(i64, u32, u32) -> u64,
}

const DAY: u64 = 864_000_000_000;

/// `lo <= t < hi`, FILETIME.
pub fn parse_date_range(v: &str) -> Option<(u64, u64)> {
    parse_date_range_with(v, &crate::win::clock())
}

pub fn parse_date_range_with(v: &str, clock: &Clock) -> Option<(u64, u64)> {
    let v = v.trim().to_ascii_lowercase();
    if let Some((a, b)) = v.split_once("..") {
        let lo = if a.trim().is_empty() { 0 } else { date_span(a.trim(), clock)?.0 };
        let hi = if b.trim().is_empty() { u64::MAX } else { date_span(b.trim(), clock)?.1 };
        return (lo < hi).then_some((lo, hi));
    }
    let (op, rest) = split_op(&v);
    let (start, end) = date_span(rest.trim(), clock)?;
    Some(match op {
        ">" => (end, u64::MAX),
        ">=" => (start, u64::MAX),
        "<" => (0, start),
        "<=" => (0, end),
        _ => (start, end),
    })
}

/// The span one date value covers.
fn date_span(v: &str, c: &Clock) -> Option<(u64, u64)> {
    let (y, m, d) = c.today;
    let today = days_from_civil(y, m, d);
    let at = |days: i64| {
        let (y, m, d) = civil_from_days(days);
        (c.midnight)(y, m, d)
    };
    let week_start = today - ((weekday(today) + 7 - c.first_day_of_week as i64) % 7);
    let month = |y: i64, m: i64| {
        // m may be out of 1..=12
        let (y, m) = (y + (m - 1).div_euclid(12), (m - 1).rem_euclid(12) + 1);
        days_from_civil(y, m as u32, 1)
    };
    let span = match v {
        "today" => (at(today), at(today + 1)),
        "yesterday" => (at(today - 1), at(today)),
        "tomorrow" => (at(today + 1), at(today + 2)),
        "thisweek" => (at(week_start), at(week_start + 7)),
        "lastweek" => (at(week_start - 7), at(week_start)),
        "thismonth" => (at(month(y, m as i64)), at(month(y, m as i64 + 1))),
        "lastmonth" => (at(month(y, m as i64 - 1)), at(month(y, m as i64))),
        "thisyear" => (at(days_from_civil(y, 1, 1)), at(days_from_civil(y + 1, 1, 1))),
        "lastyear" => (at(days_from_civil(y - 1, 1, 1)), at(days_from_civil(y, 1, 1))),
        _ => {
            if let Some(r) = relative(v, c, today, week_start, &at, &month) {
                return Some(r);
            }
            return absolute(v, c.date_order).map(|(y, m, d, unit)| match unit {
                Unit::Year => (at(days_from_civil(y, 1, 1)), at(days_from_civil(y + 1, 1, 1))),
                Unit::Month => (at(month(y, m as i64)), at(month(y, m as i64 + 1))),
                Unit::Day => {
                    let x = days_from_civil(y, m, d);
                    (at(x), at(x + 1))
                }
            });
        }
    };
    Some(span)
}

enum Unit {
    Year,
    Month,
    Day,
}

/// `last3days`, `past2weeks`, `last12hours`: from the start of that many periods back (the current one counts)
/// until now and later.
fn relative(
    v: &str,
    c: &Clock,
    today: i64,
    week_start: i64,
    at: &dyn Fn(i64) -> u64,
    month: &dyn Fn(i64, i64) -> i64,
) -> Option<(u64, u64)> {
    let rest = v.strip_prefix("last").or_else(|| v.strip_prefix("past"))?;
    let digits = rest.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(rest.len());
    let n: i64 = if digits == 0 { 1 } else { rest[..digits].parse().ok()? };
    if n < 1 {
        return None;
    }
    let unit = rest[digits..].trim_end_matches('s');
    let (y, m, _) = c.today;
    let lo = match unit {
        "minute" | "min" => c.now.saturating_sub(n as u64 * 600_000_000),
        "hour" => c.now.saturating_sub(n as u64 * 36_000_000_000),
        "day" => at(today - (n - 1)),
        "week" => at(week_start - 7 * (n - 1)),
        "month" => at(month(y, m as i64 - (n - 1))),
        "year" => at(days_from_civil(y - (n - 1), 1, 1)),
        _ => return None,
    };
    Some((lo, u64::MAX))
}

/// `2024`, `2024-05`, `2024-05-31`, `2024/5/31`, and the locale's `5/31/2024` or `31/5/2024`.
fn absolute(v: &str, order: u8) -> Option<(i64, u32, u32, Unit)> {
    let parts: Vec<&str> = v.split(['-', '/', '.']).collect();
    if parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let n: Vec<i64> = parts.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let ok = |y: i64, m: i64, d: i64| {
        (1601..=30827).contains(&y) && (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m as u32) as i64
    };
    match (n.len(), parts[0].len()) {
        (1, 4) => Some((n[0], 1, 1, Unit::Year)).filter(|&(y, ..)| ok(y, 1, 1)),
        (2, 4) => ok(n[0], n[1], 1).then_some((n[0], n[1] as u32, 1, Unit::Month)),
        (3, 4) => ok(n[0], n[1], n[2]).then_some((n[0], n[1] as u32, n[2] as u32, Unit::Day)),
        (3, _) => {
            let (y, m, d) = match order {
                1 => (n[2], n[1], n[0]),
                _ => (n[2], n[0], n[1]),
            };
            let y = if parts[2].len() == 2 { 2000 + y } else { y };
            ok(y, m, d).then_some((y, m as u32, d as u32, Unit::Day))
        }
        _ => None,
    }
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 (H. Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// 0 = Monday.
fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7) // 1970-01-01 was a Thursday
}

/// FILETIME of a UTC midnight (tests, and the fallback when the time zone can't be read).
pub fn utc_midnight(y: i64, m: u32, d: u32) -> u64 {
    ((days_from_civil(y, m, d) + 134_774) as u64) * DAY
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock() -> Clock {
        // Wednesday 2026-12-16, 15:00 UTC; weeks start on Sunday.
        Clock {
            today: (2026, 12, 16),
            now: utc_midnight(2026, 12, 16) + 15 * 36_000_000_000,
            first_day_of_week: 6,
            date_order: 0,
            midnight: utc_midnight,
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size_range("1kb"), Some((1024, 1024)));
        assert_eq!(parse_size_range(">=1.5mb"), Some((1_572_864, u64::MAX)));
        assert_eq!(parse_size_range("<10"), Some((0, 9)));
        assert_eq!(parse_size_range("1mb..2mb"), Some((1 << 20, 2 << 20)));
        assert_eq!(parse_size_range("..2"), Some((0, 2)));
        assert_eq!(parse_size_range("huge"), Some((16 * 1048576 + 1, 128 * 1048576)));
        assert_eq!(parse_size_range("12xb"), None);
        assert_eq!(parse_number_range(">3"), Some((4, u64::MAX)));
    }

    #[test]
    fn calendar() {
        for days in [-1000i64, 0, 59, 60, 365, 10_000, 20_803] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(weekday(days_from_civil(2026, 12, 16)), 2); // Wednesday
        // FILETIME of 1970-01-01 is 116444736000000000.
        assert_eq!(utc_midnight(1970, 1, 1), 116_444_736_000_000_000);
    }

    #[test]
    fn dates() {
        let c = clock();
        let day = |y, m, d| utc_midnight(y, m, d);
        assert_eq!(parse_date_range_with("today", &c), Some((day(2026, 12, 16), day(2026, 12, 17))));
        assert_eq!(parse_date_range_with("thisweek", &c), Some((day(2026, 12, 13), day(2026, 12, 20))));
        assert_eq!(parse_date_range_with("lastmonth", &c), Some((day(2026, 11, 1), day(2026, 12, 1))));
        assert_eq!(parse_date_range_with("2024", &c), Some((day(2024, 1, 1), day(2025, 1, 1))));
        assert_eq!(parse_date_range_with("2024-02", &c), Some((day(2024, 2, 1), day(2024, 3, 1))));
        assert_eq!(parse_date_range_with(">2024-02-28", &c), Some((day(2024, 2, 29), u64::MAX)));
        assert_eq!(parse_date_range_with("12/25/2025", &c), Some((day(2025, 12, 25), day(2025, 12, 26))));
        assert_eq!(parse_date_range_with("2024..2025", &c), Some((day(2024, 1, 1), day(2026, 1, 1))));
        assert_eq!(parse_date_range_with("last3days", &c), Some((day(2026, 12, 14), u64::MAX)));
        assert_eq!(parse_date_range_with("last2hours", &c).unwrap().0, c.now - 72_000_000_000);
        assert_eq!(parse_date_range_with("2024-02-30", &c), None);
        assert_eq!(parse_date_range_with("soon", &c), None);
    }
}
