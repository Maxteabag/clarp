use super::*;

/// One text in both languages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub en: String,
    pub nb: String,
}

impl Said {
    pub(super) fn new(en: impl Into<String>, nb: impl Into<String>) -> Self {
        Self {
            en: en.into(),
            nb: nb.into(),
        }
    }

    pub(super) fn json(&self) -> Value {
        json!({"en": self.en, "nb": self.nb})
    }
}

const NB_DAYS: [&str; 7] = [
    "mandag", "tirsdag", "onsdag", "torsdag", "fredag", "lørdag", "søndag",
];
const NB_MONTHS: [&str; 12] = [
    "jan.", "feb.", "mars", "april", "mai", "juni", "juli", "aug.", "sep.", "okt.", "nov.", "des.",
];

/// When an account has usage again, as both languages say it against the day it was said:
/// "18:27" / "kl. 18:27" that day, "Wed 18:27" / "onsdag kl. 18:27" within the week, and
/// "2 Dec 18:27" / "2. des. kl. 18:27" beyond. `None` for a time that is no time.
pub fn reset_words(at_ms: i64, said_at_ms: i64, zone: &jiff::tz::TimeZone) -> Option<Said> {
    let zoned = |ms: i64| {
        jiff::Timestamp::from_millisecond(ms)
            .ok()
            .map(|at| at.to_zoned(zone.clone()))
    };
    let (at, said) = (zoned(at_ms)?, zoned(said_at_ms)?);
    let clock = at.strftime("%H:%M").to_string();
    let ahead = said.date().until(at.date()).ok()?.get_days();
    let weekday = usize::from(at.weekday().to_monday_zero_offset().unsigned_abs());
    let month = usize::try_from(at.month()).ok()?.saturating_sub(1);
    Some(match ahead {
        i32::MIN..=0 => Said::new(clock.clone(), format!("kl. {clock}")),
        1..=6 => Said::new(
            format!("{} {clock}", at.strftime("%a")),
            format!("{} kl. {clock}", NB_DAYS.get(weekday)?),
        ),
        _ if at.year() == said.year() => Said::new(
            format!("{} {} {clock}", at.day(), at.strftime("%b")),
            format!("{}. {} kl. {clock}", at.day(), NB_MONTHS.get(month)?),
        ),
        _ => Said::new(
            format!("{} {} {} {clock}", at.day(), at.strftime("%b"), at.year()),
            format!(
                "{}. {} {} kl. {clock}",
                at.day(),
                NB_MONTHS.get(month)?,
                at.year()
            ),
        ),
    })
}

/// When the account has usage again, from words that say it as a time ("· resets 18:27",
/// "resets 10:10am", "resets Dec 2, 7pm"): the first such time after `at_ms`, in this zone.
pub fn said_reset(said: &str, at_ms: i64, zone: &jiff::tz::TimeZone) -> Option<i64> {
    if at_ms <= 0 {
        return None;
    }
    // A tool that names its zone says the time in it.
    let named = NAMED_ZONE_RE
        .captures(said)
        .and_then(|found| found.get(1))
        .and_then(|name| jiff::tz::TimeZone::get(name.as_str()).ok());
    let zone = named.as_ref().unwrap_or(zone);
    let written = jiff::Timestamp::from_millisecond(at_ms)
        .ok()?
        .to_zoned(zone.clone());
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let (day, hour, minute): (Option<jiff::civil::Date>, i8, i8) =
        if let Some(found) = HOST_DATE_RESET_RE.captures(said) {
            let date: i8 = found.get(1)?.as_str().parse().ok()?;
            let month = months.iter().position(|m| {
                found
                    .get(2)
                    .is_some_and(|f| f.as_str().eq_ignore_ascii_case(m))
            })?;
            let month = i8::try_from(month + 1).ok()?;
            let year: i16 = match found.get(3) {
                Some(year) => year.as_str().parse().ok()?,
                None => written.year(),
            };
            let hour = found.get(4)?.as_str().parse().ok()?;
            let minute = found.get(5)?.as_str().parse().ok()?;
            (
                Some(jiff::civil::Date::new(year, month, date).ok()?),
                hour,
                minute,
            )
        } else if let Some(found) = HOST_RESET_RE.captures(said) {
            let hour = found.get(2)?.as_str().parse().ok()?;
            let minute = found.get(3)?.as_str().parse().ok()?;
            let day = match found.get(1) {
                Some(name) => {
                    let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
                    let wanted =
                        i8::try_from(names.iter().position(|day| *day == name.as_str())?).ok()?;
                    let today = written.weekday().to_monday_zero_offset();
                    let ahead = (wanted - today).rem_euclid(7);
                    Some(
                        written
                            .date()
                            .checked_add(jiff::Span::new().days(ahead))
                            .ok()?,
                    )
                }
                None => None,
            };
            (day, hour, minute)
        } else {
            let found = TOOL_RESET_RE.captures(said)?;
            let mut hour: i8 = found.get(3)?.as_str().parse().ok()?;
            let minute: i8 = found.get(4).map_or(Some(0), |m| m.as_str().parse().ok())?;
            let pm = found.get(5)?.as_str().eq_ignore_ascii_case("p");
            if hour == 12 {
                hour = 0;
            }
            if pm {
                hour += 12;
            }
            let day = match (found.get(1), found.get(2)) {
                (Some(month), Some(date)) => {
                    let month = months
                        .iter()
                        .position(|m| month.as_str().eq_ignore_ascii_case(m))?;
                    let month = i8::try_from(month + 1).ok()?;
                    let date: i8 = date.as_str().parse().ok()?;
                    let mut day = jiff::civil::Date::new(written.year(), month, date).ok()?;
                    if day < written.date() {
                        day = jiff::civil::Date::new(written.year() + 1, month, date).ok()?;
                    }
                    Some(day)
                }
                _ => None,
            };
            (day, hour, minute)
        };
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let first = day.unwrap_or_else(|| written.date());
    let at = first.at(hour, minute, 0, 0).to_zoned(zone.clone()).ok()?;
    let at = if day.is_none() && at.timestamp() <= written.timestamp() {
        at.tomorrow().ok()?
    } else {
        at
    };
    // A reset is ahead of what said it: a day that has passed is no reset to wait for.
    (at.timestamp() > written.timestamp()).then(|| at.timestamp().as_millisecond())
}

/// One action, with its label in both languages.
pub(super) fn action(id: &str, label: &Said) -> Value {
    json!({"id": id, "label": label.json()})
}


/// (`params`). `time` is `params.time_ms`, said by the app in its locale.
pub fn placeholders(key: &str) -> &'static [&'static str] {
    match key {
        "error.usage_limit_until" => &["backend", "time"],
        "error.account_plan" => &["backend", "model"],
        "error.provider_down" => &["model"],
        "error.folder_missing" => &["folder"],
        "error.usage_limit"
        | "error.billing"
        | "error.auth"
        | "error.connection"
        | "error.provider_busy"
        | "error.invalid_request"
        | "error.timeout"
        | "error.runner_exit"
        | "error.session_locked"
        | "error.unknown" => &["backend"],
        _ => &[],
    }
}

/// Equal for the same failure: its code, its backend, and its words with every number taken
/// out (a reset time, an index, a request id differ from one to the next).
pub fn fingerprint(code: &str, backend: &str, detail: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    // A run of digits, and a run of white space, count as one sign each.
    let mut last = '\0';
    for sign in detail.chars().take(300).flat_map(char::to_lowercase) {
        let sign = if sign.is_ascii_digit() {
            '#'
        } else if sign.is_whitespace() {
            ' '
        } else {
            sign
        };
        if (sign == '#' || sign == ' ') && sign == last {
            continue;
        }
        last = sign;
        let mut bytes = [0; 4];
        for byte in sign.encode_utf8(&mut bytes).bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
    }
    format!("{code}:{backend}:{hash:08x}")
}

/// What "Copy diagnostics" puts on the clipboard: a short prompt an agent can diagnose from.
pub(super) fn copy_text(
    code: &str,
    failure: &Failure<'_>,
    text: &Said,
    detail: &str,
    zone: &jiff::tz::TimeZone,
) -> String {
    let mut out =
        String::from("A Clarp agent turn failed. Diagnose it and tell me what to change.\n\n");
    let _ = writeln!(out, "Code: {code}");
    if !failure.backend.is_empty() {
        let _ = writeln!(out, "Backend: {}", failure.backend);
    }
    if !failure.model.is_empty() {
        let _ = writeln!(out, "Model: {}", failure.model);
    }
    if !failure.trace_id.is_empty() {
        let _ = writeln!(out, "Trace: {}", failure.trace_id);
    }
    if failure.at_ms > 0
        && let Ok(at) = jiff::Timestamp::from_millisecond(failure.at_ms)
    {
        let _ = writeln!(
            out,
            "At: {}",
            at.to_zoned(zone.clone()).strftime("%Y-%m-%d %H:%M %Z")
        );
    }
    let _ = writeln!(out, "Clarp told the user: {}", text.en);
    if !detail.is_empty() {
        let _ = write!(out, "\nThe provider said:\n{detail}");
    }
    out.trim_end().to_string()
}

