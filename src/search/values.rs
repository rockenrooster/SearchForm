//! Values of `size:`, `len:`/`depth:` and `dm:`/`dc:`: a value, a comparison (`>`, `>=`, `<`, `<=`, `=`) or a
//! range (`a..b`). Dates are local years, months, days, hours or minutes (`2024-05`, `2024-05-31T14`), words such as
//! `today` and `june`, or counted from now: `lastweek` and `last3days` reach back from this moment, `prevweek` and
//! `next2months` are whole weeks and months of the calendar.

/// Inclusive byte range.
pub fn parse_size_range(v: &str) -> Option<(u64, u64)> {
    let v = v.trim().to_ascii_lowercase();
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    match v.as_str() {
        "" => Some((1, u64::MAX)),
        "empty" => Some((0, 0)),
        "tiny" => Some((1, 10 * KB)),
        "small" => Some((10 * KB + 1, 100 * KB)),
        "medium" => Some((100 * KB + 1, MB)),
        "large" => Some((MB + 1, 16 * MB)),
        "huge" => Some((16 * MB + 1, 128 * MB)),
        "gigantic" => Some((128 * MB + 1, u64::MAX)),
        _ => sizes(&v).or_else(|| range(&v, |s| sizes(s).map(|(lo, _)| lo))),
    }
}

/// Inclusive integer range (name length, depth).
pub fn parse_number_range(v: &str) -> Option<(u64, u64)> {
    let v = v.trim();
    if v.is_empty() { Some((0, u64::MAX)) } else { range(v, |s| s.trim().parse::<u64>().ok()) }
}

fn range(v: &str, one: impl Fn(&str) -> Option<u64>) -> Option<(u64, u64)> {
    if let Some((a, b)) = v.split_once("..").or_else(|| v.split_once('-')) {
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
    for op in [">=", "<=", ">", "<", "==", "="] {
        if let Some(rest) = v.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", v)
}

/// The sizes a number with a unit (binary) stands for: `1kb` all that round down to 1 KB, 1024 to 2047; `1.5kb` 1536
/// to 1638; `200` just that.
fn sizes(s: &str) -> Option<(u64, u64)> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let mult: u64 = match unit.trim() {
        "" | "b" | "bytes" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    let value: f64 = num.parse().ok()?;
    // One more in the last digit given.
    let step = 0.1f64.powi(num.split_once('.').map_or(0, |(_, d)| d.len().min(20) as i32));
    let at = |v: f64| (v * mult as f64).ceil();
    let (lo, next) = (at(value), at(value + step));
    (next < u64::MAX as f64).then_some((lo as u64, if mult == 1 { lo as u64 } else { (next as u64 - 1).max(lo as u64) }))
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

const SECOND: u64 = 10_000_000;
const DAY: u64 = 86_400 * SECOND;
const MONTHS: [&str; 12] =
    ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
const WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Unit {
    Year,
    Month,
    Week,
    Day,
    /// Shorter ones, by their length.
    Time(u64),
}

impl Unit {
    fn parse(s: &str) -> Option<Unit> {
        Some(match s.trim_end_matches('s') {
            "year" => Unit::Year,
            "month" => Unit::Month,
            "week" => Unit::Week,
            "day" => Unit::Day,
            "hour" => Unit::Time(3600 * SECOND),
            "minute" | "min" => Unit::Time(60 * SECOND),
            "second" | "sec" => Unit::Time(SECOND),
            _ => return None,
        })
    }
}

impl Clock {
    /// Local midnight of a day (since 1970).
    fn at(&self, day: i64) -> u64 {
        match civil_from_days(day) {
            (y, ..) if y < 1601 => 0,
            (y, ..) if y > 30827 => u64::MAX,
            (y, m, d) => (self.midnight)(y, m, d),
        }
    }

    /// Where the `k`th period after the current one starts.
    fn period(&self, u: Unit, k: i64) -> u64 {
        let (y, m, d) = self.today;
        let today = days_from_civil(y, m, d);
        match u {
            Unit::Year => self.at(days_from_civil(y + k, 1, 1)),
            Unit::Month => self.at(month_start(y, m as i64 + k)),
            Unit::Week => self.at(today - (weekday(today) + 7 - self.first_day_of_week as i64) % 7 + 7 * k),
            Unit::Day => self.at(today + k),
            Unit::Time(len) => {
                let midnight = self.at(today).min(self.now);
                (midnight + (self.now - midnight) / len * len).saturating_add_signed(k * len as i64)
            }
        }
    }

    /// This moment, `k` periods later.
    fn shifted(&self, u: Unit, k: i64) -> u64 {
        let (y, m, d) = self.today;
        match u {
            Unit::Week => self.now.saturating_add_signed(7 * k * DAY as i64),
            Unit::Day => self.now.saturating_add_signed(k * DAY as i64),
            Unit::Time(len) => self.now.saturating_add_signed(k * len as i64),
            Unit::Year | Unit::Month => {
                let start = month_start(y, m as i64 + if u == Unit::Year { 12 * k } else { k });
                let (y2, m2, _) = civil_from_days(start);
                let time = self.now.saturating_sub(self.at(days_from_civil(y, m, d)));
                self.at(start + d.min(days_in_month(y2, m2)) as i64 - 1).saturating_add(time)
            }
        }
    }
}

/// The first day of a month; `m` may be out of 1..=12.
fn month_start(y: i64, m: i64) -> i64 {
    days_from_civil(y + (m - 1).div_euclid(12), (m - 1).rem_euclid(12) as u32 + 1, 1)
}

/// `lo <= t < hi`, FILETIME.
pub fn parse_date_range(v: &str) -> Option<(u64, u64)> {
    parse_date_range_with(v, &crate::win::clock())
}

pub fn parse_date_range_with(v: &str, clock: &Clock) -> Option<(u64, u64)> {
    let v = v.trim().to_ascii_lowercase();
    match v.as_str() {
        "" => return Some((1, u64::MAX)),
        "unknown" => return Some((0, 1)),
        _ => {}
    }
    if let Some((a, b)) = v.split_once("..") {
        let lo = if a.trim().is_empty() { 0 } else { date_span(a.trim(), clock)?.0 };
        let hi = if b.trim().is_empty() { u64::MAX } else { date_span(b.trim(), clock)?.1 };
        return (lo < hi).then_some((lo, hi));
    }
    let (op, rest) = split_op(&v);
    let (start, end, ago) = date_span(rest.trim(), clock)?;
    // Counted back from now, more is longer ago: `>last3days` is older than three days.
    Some(match (op, ago) {
        (">", false) | ("<", true) => (end, u64::MAX),
        (">=", false) | ("<=", true) => (start, u64::MAX),
        ("<", false) | (">", true) => (0, start),
        ("<=", false) | (">=", true) => (0, end),
        _ if ago && start == end => (start, u64::MAX),
        _ => (start, end),
    })
}

/// The span one date value covers, and whether it is counted back from now (`last3days` is the moment three days ago).
fn date_span(v: &str, c: &Clock) -> Option<(u64, u64, bool)> {
    let (y, m, d) = c.today;
    let today = days_from_civil(y, m, d);
    let days = |from: i64, to: i64| Some((c.at(from), c.at(to), false));
    let named = |names: &[&str]| names.iter().position(|n| *n == v || n[..3] == *v).map(|i| i as i64);
    if let Some(i) = named(&MONTHS) {
        return days(month_start(y, i + 1), month_start(y, i + 2)); // this year's
    }
    if let Some(i) = named(&WEEKDAYS) {
        let day = today - (weekday(today) - i).rem_euclid(7); // the latest one, today included
        return days(day, day + 1);
    }
    match v {
        "today" => return days(today, today + 1),
        "yesterday" => return days(today - 1, today),
        "tomorrow" => return days(today + 1, today + 2),
        _ => {}
    }
    if let Some((word, n, u)) = counted(v) {
        let k = n.unwrap_or(1);
        return Some(match word {
            "this" | "current" => (c.period(u, 0), c.period(u, 1), false),
            "prev" => (c.period(u, -k), c.period(u, 0), true),
            "coming" if n.is_some() => (c.now, c.shifted(u, k), false),
            "next" | "coming" => (c.period(u, 1), c.period(u, 1 + k), false),
            _ => (c.shifted(u, -k), c.shifted(u, -k), true),
        });
    }
    let (day, time) = v.split_once('t').unwrap_or((v, ""));
    let (y, m, d, u) = absolute(day, c.date_order, y)?;
    if !time.is_empty() {
        let (secs, len) = time_of_day(time).filter(|_| u == Unit::Day)?;
        let start = c.at(days_from_civil(y, m, d)) + secs * SECOND;
        return Some((start, start + len * SECOND, false));
    }
    match u {
        Unit::Year => days(days_from_civil(y, 1, 1), days_from_civil(y + 1, 1, 1)),
        Unit::Month => days(month_start(y, m as i64), month_start(y, m as i64 + 1)),
        _ => days(days_from_civil(y, m, d), days_from_civil(y, m, d) + 1),
    }
}

/// `last3days`, `nextweek`, `5hours`: the word, the number if there is one, the unit.
fn counted(v: &str) -> Option<(&str, Option<i64>, Unit)> {
    let words = ["last", "past", "prev", "this", "current", "next", "coming"];
    let word = words.into_iter().find(|w| v.starts_with(w)).unwrap_or("");
    let rest = &v[word.len()..];
    let digits = rest.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(rest.len());
    let n: Option<i64> = if digits == 0 { None } else { Some(rest[..digits].parse().ok().filter(|n| (1..=100_000).contains(n))?) };
    if word.is_empty() && n.is_none() {
        return None;
    }
    Some((word, n, Unit::parse(&rest[digits..])?))
}

/// `14`, `14:30`, `14:30:15`: seconds since midnight, and how many it covers.
fn time_of_day(v: &str) -> Option<(u64, u64)> {
    let n: Vec<u64> = v.split(':').map(|p| p.parse().ok().filter(|_| p.len() <= 2)).collect::<Option<_>>()?;
    let (h, m, s) = (n[0], n.get(1).copied().unwrap_or(0), n.get(2).copied().unwrap_or(0));
    (h < 24 && m < 60 && s < 60 && n.len() <= 3).then_some((h * 3600 + m * 60 + s, [3600, 60, 1][n.len() - 1]))
}

/// `2024`, `2024-05`, `05/2024`, `2024-05-31`, `2024/5/31`, `20240531`, and the locale's `5/31/2024` or `31/5/2024`,
/// also without the year.
fn absolute(v: &str, order: u8, this_year: i64) -> Option<(i64, u32, u32, Unit)> {
    let parts: Vec<&str> = v.split(['-', '/', '.']).collect();
    if parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let n: Vec<i64> = parts.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (y, m, d, unit) = match (n.len(), parts[0].len()) {
        (1, 4) => (n[0], 1, 1, Unit::Year),
        (1, 8) => (n[0] / 10_000, n[0] / 100 % 100, n[0] % 100, Unit::Day),
        (2, 4) => (n[0], n[1], 1, Unit::Month),
        (2, _) if parts[1].len() == 4 => (n[1], n[0], 1, Unit::Month),
        (2, _) if order == 1 => (this_year, n[1], n[0], Unit::Day),
        (2, _) => (this_year, n[0], n[1], Unit::Day),
        (3, 4) => (n[0], n[1], n[2], Unit::Day),
        (3, _) => {
            let y = if parts[2].len() == 2 { 2000 + n[2] } else { n[2] };
            if order == 1 { (y, n[1], n[0], Unit::Day) } else { (y, n[0], n[1], Unit::Day) }
        }
        _ => return None,
    };
    ((1601..=30827).contains(&y) && (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m as u32) as i64)
        .then_some((y, m as u32, d as u32, unit))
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

    const HOUR: u64 = 3600 * SECOND;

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
        assert_eq!(parse_size_range("1kb"), Some((1024, 2047)), "as Everything reads it");
        assert_eq!(parse_size_range("1.5kb"), Some((1536, 1638)));
        assert_eq!(parse_size_range("1.55kb"), Some((1588, 1597)));
        assert_eq!((parse_size_range("=1kb"), parse_size_range(">1kb")), (Some((1024, 1024)), Some((1025, u64::MAX))));
        assert_eq!((parse_size_range("1000"), parse_size_range("1kb-2kb")), (Some((1000, 1000)), Some((1024, 2048))));
        assert_eq!((parse_size_range(""), parse_number_range("")), (Some((1, u64::MAX)), Some((0, u64::MAX))));
        assert_eq!((parse_size_range("99999999999999tb"), parse_size_range("..kb"), parse_size_range("1.2.3")), (None, None, None));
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
        assert_eq!(parse_date_range_with("prevmonth", &c), Some((day(2026, 11, 1), day(2026, 12, 1))));
        assert_eq!(parse_date_range_with("prev2weeks", &c), Some((day(2026, 11, 29), day(2026, 12, 13))));
        assert_eq!(parse_date_range_with("nextyear", &c), Some((day(2027, 1, 1), day(2028, 1, 1))));
        assert_eq!(parse_date_range_with("next3days", &c), Some((day(2026, 12, 17), day(2026, 12, 20))));
        assert_eq!(parse_date_range_with("prevhour", &c), Some((c.now - HOUR, c.now)));
        assert_eq!(parse_date_range_with("coming2hours", &c), Some((c.now, c.now + 2 * HOUR)));
        assert_eq!(parse_date_range_with("june", &c), Some((day(2026, 6, 1), day(2026, 7, 1))));
        assert_eq!(parse_date_range_with("thu", &c), Some((day(2026, 12, 10), day(2026, 12, 11))), "the latest Thursday");
        assert_eq!(parse_date_range_with("wednesday", &c), parse_date_range_with("today", &c));
        assert_eq!(parse_date_range_with("2024", &c), Some((day(2024, 1, 1), day(2025, 1, 1))));
        assert_eq!(parse_date_range_with("2024-02", &c), Some((day(2024, 2, 1), day(2024, 3, 1))));
        assert_eq!(parse_date_range_with(">2024-02-28", &c), Some((day(2024, 2, 29), u64::MAX)));
        assert_eq!(parse_date_range_with("12/25/2025", &c), Some((day(2025, 12, 25), day(2025, 12, 26))));
        assert_eq!(parse_date_range_with("2024..2025", &c), Some((day(2024, 1, 1), day(2026, 1, 1))));
        // Back from this moment; more is longer ago.
        let three = c.now - 3 * DAY;
        assert_eq!(parse_date_range_with("last3days", &c), Some((three, u64::MAX)));
        assert_eq!((parse_date_range_with(">last3days", &c), parse_date_range_with("<3days", &c)), (Some((0, three)), Some((three, u64::MAX))));
        assert_eq!(parse_date_range_with("last3days..yesterday", &c), Some((three, day(2026, 12, 16))));
        assert_eq!(parse_date_range_with("lastmonth", &c).unwrap().0, day(2026, 11, 16) + 15 * HOUR);
        assert_eq!(parse_date_range_with("last10months", &c).unwrap().0, day(2026, 2, 16) + 15 * HOUR);
        let end_of_march = Clock { today: (2028, 3, 31), now: day(2028, 3, 31), ..clock() };
        assert_eq!(parse_date_range_with("lastmonth", &end_of_march).unwrap().0, day(2028, 2, 29));
        assert_eq!((parse_date_range_with(">prevweek", &c), parse_date_range_with("<prevweek", &c)), (Some((0, day(2026, 12, 6))), Some((day(2026, 12, 13), u64::MAX))));
        // Times, and other ways to write a date.
        assert_eq!(parse_date_range_with("2024-05-06T07", &c), Some((day(2024, 5, 6) + 7 * HOUR, day(2024, 5, 6) + 8 * HOUR)));
        assert_eq!(parse_date_range_with("2024-05-06t07:30", &c).map(|r| r.1 - r.0), Some(HOUR / 60));
        assert_eq!(parse_date_range_with("20240506", &c), Some((day(2024, 5, 6), day(2024, 5, 7))));
        assert_eq!(parse_date_range_with("05/2024", &c), parse_date_range_with("2024-05", &c));
        assert_eq!(parse_date_range_with("12/17", &c), Some((day(2026, 12, 17), day(2026, 12, 18))));
        assert_eq!((parse_date_range_with("", &c), parse_date_range_with("unknown", &c)), (Some((1, u64::MAX)), Some((0, 1))));
        assert_eq!(parse_date_range_with("last9999years", &c), Some((15 * HOUR, u64::MAX)));
        for bad in ["2024-02-30", "soon", "last", "last0days", "last999999999999999999days", "2024-05T07", "2024-05-06T24", "-", "t", "\u{e9}"] {
            assert_eq!(parse_date_range_with(bad, &c), None, "{bad}");
        }
    }
}
