//! Five-field UTC cron expression parser and next-run calculator.

use std::collections::BTreeSet;

use crate::text;

const MINUTE_S: i64 = 60;
const HOUR_S: i64 = 3_600;
const DAY_S: i64 = 86_400;
/// Maximum search horizon when computing the next scheduled minute.
const AHEAD_S: i64 = 366 * DAY_S;

/// Named cron shortcuts expanded before 5-field parsing.
fn shortcut(expression: &str) -> Option<&'static str> {
    Some(match expression {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        _ => return None,
    })
}

/// A whole number in a cron field: ASCII digits only, no signs, underscores, or whitespace.
fn number(raw: &str) -> Result<i128, String> {
    text::parse_ascii_digits(raw)
        .ok_or_else(|| format!("Not a cron number: {}", text::repr_text(raw)))
}

/// Parses one cron field: comma-separated values, ranges, `*`, and `/step` qualifiers.
fn field(raw: &str, least: i128, most: i128) -> Result<BTreeSet<i64>, String> {
    let mut allowed = BTreeSet::new();
    let mut stepped = |from: i128, to: i128, step: i128| {
        let short = least.saturating_sub(from);
        let first = if short <= 0 {
            Some(from)
        } else {
            let steps = short.saturating_add(step - 1) / step;
            steps.checked_mul(step).and_then(|up| from.checked_add(up))
        };
        let mut next = first;
        while let Some(value) = next.filter(|value| *value <= to.min(most)) {
            allowed.insert(value as i64);
            next = value.checked_add(step);
        }
    };
    for part in text::strip(raw).split(',') {
        let part = text::strip(part);
        if part.is_empty() {
            continue;
        }
        if let Some((range, step)) = part.split_once('/') {
            let step = number(step)?;
            if step <= 0 {
                return Err(format!("Step must be > 0 in {part}"));
            }
            let (from, to) = match range.split_once('-') {
                _ if range == "*" => (least, most),
                Some((from, to)) => (number(from)?, number(to)?),
                None => (number(range)?, most),
            };
            stepped(from, to, step);
        } else if let Some((from, to)) = part.split_once('-') {
            stepped(number(from)?, number(to)?, 1);
        } else if part == "*" {
            stepped(least, most, 1);
        } else {
            let value = number(part)?;
            if !(least..=most).contains(&value) {
                return Err(format!("Value {value} out of range ({least}-{most})"));
            }
            stepped(value, value, 1);
        }
    }
    if allowed.is_empty() {
        return Err(format!("Empty or invalid field expression: {raw}"));
    }
    Ok(allowed)
}

/// A parsed 5-field UTC cron expression (Sunday is 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    pub minutes: BTreeSet<i64>,
    pub hours: BTreeSet<i64>,
    pub days: BTreeSet<i64>,
    pub months: BTreeSet<i64>,
    pub weekdays: BTreeSet<i64>,
}

/// Parses a 5-field cron expression or named shortcut (`@hourly`, `@daily`, `@midnight`, `@weekly`,
/// `@monthly`).
pub fn parse(expression: &str) -> Result<Cron, String> {
    let stripped = text::strip(expression);
    let fields: Vec<&str> = shortcut(stripped)
        .unwrap_or(stripped)
        .split(text::blank)
        .filter(|part| !part.is_empty())
        .collect();
    let [minutes, hours, days, months, weekdays] = fields.as_slice() else {
        return Err(format!(
            "Cron expression must have 5 fields, got {}: {expression}",
            fields.len()
        ));
    };
    Ok(Cron {
        minutes: field(minutes, 0, 59)?,
        hours: field(hours, 0, 23)?,
        days: field(days, 1, 31)?,
        months: field(months, 1, 12)?,
        // Sunday may be written as 0 or 7.
        weekdays: field(weekdays, 0, 7)?
            .into_iter()
            .map(|day| day % 7)
            .collect(),
    })
}

/// Converts days since 1970-01-01 to civil `(year, month, day)`.
pub(crate) fn date(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub(crate) fn days_in(year: i64, month: i64) -> i64 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl Cron {
    /// Returns the first matching UTC minute strictly after `from_ms` as epoch milliseconds,
    /// or `None` if no match occurs within 366 days.
    pub fn next_run(&self, from_ms: i64) -> Option<i64> {
        let mut at = from_ms.div_euclid(60_000) * MINUTE_S + MINUTE_S;
        let until = at + AHEAD_S;
        while at < until {
            let (days, of_day) = (at.div_euclid(DAY_S), at.rem_euclid(DAY_S));
            let (hour, minute) = (of_day / HOUR_S, of_day % HOUR_S / MINUTE_S);
            let (year, month, day) = date(days);
            if !self.months.contains(&month) {
                at += (days_in(year, month) - day + 1) * DAY_S - of_day;
                continue;
            }
            // 1970-01-01 was a Thursday (weekday 4).
            let weekday = (days + 4).rem_euclid(7);
            if !self.days.contains(&day) || !self.weekdays.contains(&weekday) {
                at += DAY_S - of_day;
                continue;
            }
            if !self.hours.contains(&hour) {
                at += HOUR_S - minute * MINUTE_S;
                continue;
            }
            if self.minutes.contains(&minute) {
                return Some(at * 1_000);
            }
            at += MINUTE_S;
        }
        None
    }
}

/// Parses `expression` and returns the next matching UTC epoch millisecond after `from_ms`.
pub fn next_run(expression: &str, from_ms: i64) -> Result<Option<i64>, String> {
    Ok(parse(expression)?.next_run(from_ms))
}
