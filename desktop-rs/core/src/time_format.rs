//! Chat-list stamps, transcript day headings and running durations, in the
//! app's language (`i18n::format`). `now` is injected so tests are
//! deterministic; instants are shown in `now`'s time zone.

use chrono::{DateTime, Datelike, Days, FixedOffset, NaiveDate, NaiveDateTime, TimeZone};

use crate::i18n::{self, format};

static CLOCK_24H: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Settings → Time format: times as "18:10" instead of "6:10 PM".
pub fn set_clock_24h(on: bool) {
    CLOCK_24H.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn short_time<Tz: TimeZone>(moment: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let clock = if CLOCK_24H.load(std::sync::atomic::Ordering::Relaxed) { format::Clock::H24 } else { format::Clock::H12 };
    format::time(i18n::current(), moment.time(), clock)
}

fn short_date(day: NaiveDate) -> String {
    format::date_short(i18n::current(), day)
}

/// ISO-8601 with or without milliseconds; an instant without an offset is
/// read in `zone` (Qt reads it as local time).
fn parse_iso<Tz: TimeZone>(timestamp: &str, zone: &Tz) -> Option<DateTime<Tz>> {
    if timestamp.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::<FixedOffset>::parse_from_rfc3339(timestamp) {
        return Some(parsed.with_timezone(zone));
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(timestamp, format).ok())
        .and_then(|naive| zone.from_local_datetime(&naive).earliest())
}

/// Zero-allocation fast path for standard ASCII RFC3339 / ISO-8601 UTC and
/// fixed-offset timestamps (`YYYY-MM-DDTHH:MM:SS[.frac][Z|±HH:MM]`) from
/// year 1971 onward. Returns `None` for unusual inputs so `parse_iso` falls
/// back to `chrono`.
fn parse_rfc3339_fast_ms(timestamp: &str) -> Option<i64> {
    let b = timestamp.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let d = |i: usize| -> Option<u32> {
        let c = *b.get(i)?;
        c.is_ascii_digit().then(|| u32::from(c - b'0'))
    };
    if b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year = d(0)? * 1000 + d(1)? * 100 + d(2)? * 10 + d(3)?;
    if year < 1971 {
        return None;
    }
    let month = d(5)? * 10 + d(6)?;
    let day = d(8)? * 10 + d(9)?;
    let hour = d(11)? * 10 + d(12)?;
    let minute = d(14)? * 10 + d(15)?;
    let second = d(17)? * 10 + d(18)?;
    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > max_day || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut pos = 19;
    let mut millis: i64 = 0;
    if b.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        let mut scale = 100i64;
        while let Some(&c) = b.get(pos) {
            if !c.is_ascii_digit() {
                break;
            }
            if scale > 0 {
                millis += i64::from(c - b'0') * scale;
                scale /= 10;
            }
            pos += 1;
        }
        let frac_len = pos - frac_start;
        if frac_len == 0 || frac_len > 9 {
            return None;
        }
    }
    let offset_secs: i64 = match b.get(pos) {
        None => 0,
        Some(b'Z' | b'z') if pos + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) if pos + 6 == b.len() && b[pos + 3] == b':' => {
            let oh = d(pos + 1)? * 10 + d(pos + 2)?;
            let om = d(pos + 4)? * 10 + d(pos + 5)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let secs = i64::from(oh) * 3600 + i64::from(om) * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    let y = if month <= 2 { i64::from(year) - 1 } else { i64::from(year) };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = u64::from(if month > 2 { month - 3 } else { month + 9 });
    let doy = (153 * m_adj + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    let secs = days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second) - offset_secs;
    Some(secs * 1_000 + millis)
}

/// An ISO-8601 instant as milliseconds since the epoch (UTC without an
/// offset, as the Host writes them).
pub fn epoch_ms(timestamp: &str) -> Option<i64> {
    if timestamp.is_empty() {
        return None;
    }
    if let Some(ms) = parse_rfc3339_fast_ms(timestamp) {
        return Some(ms);
    }
    parse_iso(timestamp, &chrono::Utc).map(|t| t.timestamp_millis())
}

fn previous_day(day: NaiveDate) -> NaiveDate {
    day.checked_sub_days(Days::new(1)).unwrap_or(day)
}

fn day_heading(day: NaiveDate, today: NaiveDate) -> String {
    if day == today || day == previous_day(today) {
        format::relative_day(i18n::current(), day, today).unwrap_or_default()
    } else if day.year() == today.year() {
        format::day_month_long(i18n::current(), day)
    } else {
        short_date(day)
    }
}

/// Chat-list stamp for an epoch-milliseconds instant: today → short time,
/// yesterday → "Yesterday", within a week → weekday, this year → "Jun 12",
/// older → short date. Empty for a missing or zero instant.
pub fn chat_stamp<Tz: TimeZone>(epoch_millis: i64, now: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    if epoch_millis <= 0 {
        return String::new();
    }
    let Some(moment) = now.timezone().timestamp_millis_opt(epoch_millis).single() else {
        return String::new();
    };
    let (day, today) = (moment.date_naive(), now.date_naive());
    if day == today {
        short_time(&moment)
    } else if day == previous_day(today) {
        format::relative_day(i18n::current(), day, today).unwrap_or_default()
    } else if day < today && (today - day).num_days() < 7 {
        format::weekday(i18n::current(), day)
    } else if day.year() == today.year() {
        format::day_month(i18n::current(), day)
    } else {
        short_date(day)
    }
}

/// Short clock time for an ISO-8601 message timestamp, or empty.
pub fn clock_time<Tz: TimeZone>(timestamp: &str, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    parse_iso(timestamp, zone).map(|m| short_time(&m)).unwrap_or_default()
}

/// Heading for the day a message belongs to, or empty when it falls on the
/// same day as `previous`. An unparseable timestamp never opens a day.
pub fn day_separator<Tz: TimeZone>(timestamp: &str, previous: &str, now: &DateTime<Tz>) -> String {
    let zone = now.timezone();
    let Some(moment) = parse_iso(timestamp, &zone) else {
        return String::new();
    };
    if parse_iso(previous, &zone).is_some_and(|p| p.date_naive() == moment.date_naive()) {
        return String::new();
    }
    day_heading(moment.date_naive(), now.date_naive())
}

fn number(n: i64) -> String {
    format::number(i18n::current(), n)
}

/// Compact running time: "12s", "4m", "1h 05m", "3d". Negative reads "0s".
pub fn compact_duration(milliseconds: i64) -> String {
    let tag = i18n::current();
    let seconds = (milliseconds / 1000).max(0);
    if seconds < 60 {
        return format::span(tag, format::Span::Seconds, &number(seconds), "");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format::span(tag, format::Span::Minutes, &number(minutes), "");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format::span(tag, format::Span::HoursMinutes, &number(hours), &format!("{:02}", minutes % 60));
    }
    format::span(tag, format::Span::Days, &number(hours / 24), "")
}

/// A running turn's time for the chat list, ticking each second: "12s",
/// "6m 39s", "1h 05m". A start ahead of the local clock reads "0s".
pub fn turn_elapsed(milliseconds: i64) -> String {
    let tag = i18n::current();
    let seconds = (milliseconds / 1000).max(0);
    if seconds < 60 {
        return format::span(tag, format::Span::Seconds, &number(seconds), "");
    }
    if seconds < 3600 {
        return format::span(tag, format::Span::MinutesSeconds, &number(seconds / 60), &format!("{:02}", seconds % 60));
    }
    format::span(tag, format::Span::HoursMinutes, &number(seconds / 3600), &format!("{:02}", seconds / 60 % 60))
}

#[cfg(test)]
mod fast_iso_tests {
    use super::*;

    #[test]
    fn fast_epoch_ms_matches_chrono_across_formats() {
        let samples = [
            "2026-11-25T10:02:03Z",
            "2026-11-25T10:02:03.5Z",
            "2026-11-25T10:02:03.12Z",
            "2026-11-25T10:02:03.123Z",
            "2026-11-25T10:02:03.123456789Z",
            "2026-11-25T10:02:03.456+02:00",
            "2026-11-25T10:02:03.456-05:30",
            "2024-02-29T23:59:59.999Z",
            "2000-02-29T00:00:00Z",
            "2026-11-25T10:02:03.789",
            "2026-11-25T10:02:03",
            "2026-11-25T10:02",
            "1970-01-01T00:00:00.000Z",
            "2023-02-29T00:00:00Z",
            "not-a-timestamp",
            "",
        ];
        for s in samples {
            let expected = parse_iso(s, &chrono::Utc).map(|t| t.timestamp_millis());
            assert_eq!(epoch_ms(s), expected, "mismatch for {s:?}");
        }
    }
}
