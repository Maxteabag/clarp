//! Quota status projections, usage meters, and timestamp formatting.

use super::*;

impl Kept {
    /// An app asks, while the Host is on a login of the tool or on none. Limits whose
    /// window has begun anew since they were told are told as no longer known first
    /// (`_reconcile_expired_limits`); then what is shown.
    pub fn asked(
        &mut self,
        tool: Tool<'_>,
        login: Option<Login<'_>>,
        now_ms: i64,
        new_id: &mut dyn FnMut(&str) -> String,
    ) -> Shown {
        let mut events = Vec::new();
        for at in 0..self.episodes.len() {
            let episode = &self.episodes[at];
            let limited = matches!(episode.current_kind.as_str(), "warning" | "hard_limit");
            if episode.status != "open" || !limited {
                continue;
            }
            let its_window = self.windows.iter().find(|window| {
                window.window_id == episode.window_id && window.generation == episode.generation
            });
            let Some(resets_at) = its_window.and_then(|window| window.resets_at.clone()) else {
                continue;
            };
            if !from_text(&resets_at).is_some_and(|reset_ms| now_ms >= reset_ms) {
                continue;
            }
            let told = Told {
                kind: "unknown",
                threshold_id: None,
                used: None,
                resets_at: Some(&resets_at),
                freshness: "stale",
                source_kind: "reset_passed",
            };
            events.extend(self.tell(tool, at, &told, now_ms, new_id));
        }
        Shown {
            events,
            provider: self.provider(tool, login, now_ms),
            row: self.row(tool.provider, now_ms),
        }
    }

    /// The windows an app is shown, of the account the Host is on: the newest word of the
    /// five hours and of the week, each with whether it is fresh and where its limit stands.
    pub(super) fn shown(&self, login: Option<Login<'_>>, now_ms: i64) -> Vec<ShownWindow<'_>> {
        // Whose windows: the account's that the Host is on, as far as an account is known
        // (a window of no known account is its login's); any, where the Host is on no login.
        let of_the_login = |window: &&Window| match (login, &window.account) {
            (None, _) => true,
            (Some(login), Some(account)) => login.account == Some(account.as_str()),
            (Some(login), None) => window.generation == login.generation,
        };
        // The newest word of them (of two as new, the one kept last) says under which login
        // they are shown: what an earlier login of the account said is not shown beside it.
        let mut said_last: Option<&Window> = None;
        for window in self.windows.iter().filter(of_the_login) {
            if said_last.is_none_or(|kept| window.observed_at_ms >= kept.observed_at_ms) {
                said_last = Some(window);
            }
        }
        let Some(generation) = said_last.map(|window| window.generation.as_str()) else {
            return Vec::new();
        };
        let mut shown = Vec::new();
        for kind in ["five_hour", "seven_day", "unknown"] {
            let of_kind = |window: &&Window| window.generation == generation && window.kind == kind;
            // The newest word of a window of this kind; of two as new, the one kept first.
            let mut latest: Option<&Window> = None;
            for window in self.windows.iter().filter(of_kind) {
                if latest.is_none_or(|kept| window.observed_at_ms > kept.observed_at_ms) {
                    latest = Some(window);
                }
            }
            let Some(window) = latest else {
                continue;
            };
            let age = (now_ms - window.observed_at_ms).max(0);
            let reset = window.resets_at.as_deref().and_then(from_text);
            let fresh = age <= WINDOW_FRESH_MS && !reset.is_some_and(|reset_ms| now_ms >= reset_ms);
            let of_window = |episode: &&Episode| {
                episode.window_id == window.window_id && episode.generation == window.generation
            };
            // The limit of the five hours: the stretch of this window that began last.
            let mut episode: Option<&Episode> = None;
            for candidate in self.episodes.iter().filter(of_window) {
                if episode.is_none_or(|kept| candidate.opened_at_ms > kept.opened_at_ms) {
                    episode = Some(candidate);
                }
            }
            let episode = episode.filter(|_| kind != "seven_day");
            let state = match episode.map(|episode| episode.current_kind.as_str()) {
                None if fresh && window.used.is_some() => "normal",
                None => "unknown",
                // A limit nobody has heard of lately is not known to stand.
                Some("warning" | "hard_limit") if !fresh => "unknown",
                Some(told) => told,
            };
            shown.push(ShownWindow {
                window,
                kind,
                fresh,
                state,
                episode,
            });
        }
        shown
    }

    /// The provider as an app's usage screen reads it (`_structured_provider`).
    fn provider(&self, tool: Tool<'_>, login: Option<Login<'_>>, now_ms: i64) -> Value {
        let shown = self.shown(login, now_ms);
        // The newest word among them; of two as new, the five hours'.
        let mut newest: Option<&Window> = None;
        for one in &shown {
            if newest.is_none_or(|kept| one.window.observed_at_ms > kept.observed_at_ms) {
                newest = Some(one.window);
            }
        }
        let Some(newest) = newest else {
            return json!({
                "provider_id": tool.provider,
                "provider_instance_id": tool.instance,
                "freshness": "unknown",
                "observed_at": null,
                "source": { "kind": "unavailable", "detail": NOTHING_SEEN },
                "windows": [],
            });
        };
        let all_fresh = shown.iter().all(|one| one.fresh);
        let windows: Vec<Value> = shown
            .iter()
            .map(|one| {
                let window = one.window;
                json!({
                    "window_id": window.window_id,
                    "kind": one.kind,
                    "scope": "account",
                    "unit": "percent",
                    "used_percentage": window.used,
                    "resets_at": window.resets_at,
                    "observed_at": moment(window.observed_at_ms),
                    "freshness": if one.fresh { "fresh" } else { "stale" },
                    "source": { "kind": window.source_kind, "detail": window.source_detail },
                    "limit": {
                        "state": one.state,
                        "episode_id": one.episode.map(|episode| &episode.episode_id),
                        "provider_limit_event_id":
                            one.episode.and_then(|episode| episode.current_event_id.as_ref()),
                    },
                })
            })
            .collect();
        json!({
            "provider_id": tool.provider,
            "provider_instance_id": tool.instance,
            "freshness": if all_fresh { "fresh" } else { "stale" },
            "observed_at": moment(newest.observed_at_ms),
            "source": { "kind": newest.source_kind, "detail": newest.source_detail },
            "windows": windows,
        })
    }

    /// A turn of the tool completed on this login (or on none that could be read), whatever
    /// agent's: an account that served a turn was not used up when it did. A limit of which
    /// nothing was known but that a turn failed for it is over with that: told as recovered,
    /// and its window is no more. (The Python Host ends such a limit when it asks the
    /// provider and is told that all is well, `_resolve_unknown_terminals`: the same ending,
    /// for a Host that asks nobody.) Answers the events to tell.
    pub fn completed(
        &mut self,
        tool: Tool<'_>,
        login: Option<Login<'_>>,
        at_ms: i64,
        new_id: &mut dyn FnMut(&str) -> String,
    ) -> Vec<Value> {
        self.done_ms = Some(self.done_ms.map_or(at_ms, |done| done.max(at_ms)));
        self.clear_unknown(tool, login, at_ms, new_id)
    }

    pub(super) fn clear_unknown(
        &mut self,
        tool: Tool<'_>,
        login: Option<Login<'_>>,
        at_ms: i64,
        new_id: &mut dyn FnMut(&str) -> String,
    ) -> Vec<Value> {
        // Whose such limits: this login's, those kept under no login, and those of this
        // login's account under whichever login.
        let generation = login.map_or(NO_LOGIN, |login| login.generation);
        let account = login.and_then(|login| login.account);
        let over = |window: &Window| {
            let of_the_login = window.generation == generation || window.generation == NO_LOGIN;
            let of_the_account = account.is_some() && window.account.as_deref() == account;
            window.kind == "unknown" && (of_the_login || of_the_account)
        };
        if !self.windows.iter().any(over) {
            return Vec::new();
        }
        let mut events = Vec::new();
        for at in 0..self.episodes.len() {
            let episode = &self.episodes[at];
            let its_window = self.windows.iter().find(|window| {
                window.window_id == episode.window_id && window.generation == episode.generation
            });
            if episode.status != "open" || !its_window.is_some_and(over) {
                continue;
            }
            let told = Told {
                kind: "recovered",
                threshold_id: None,
                used: None,
                resets_at: None,
                freshness: "fresh",
                source_kind: "provider_reported",
            };
            events.extend(self.tell(tool, at, &told, at_ms, new_id));
        }
        self.windows.retain(|window| !over(window));
        self.forget(at_ms);
        events
    }

    /// Whether the account the Host is on is used up, as far as what was said of it stands,
    /// and what an agent's row says of its tool then (`backend_usage.exhausted_backends`): a
    /// window that is fresh and all used, or at its hard limit, unless a turn of the tool
    /// completed since that was said. What is no longer fresh says nothing: an account
    /// that was filled up or changed for another does not stay marked.
    pub fn used_up(&self, tool: Tool<'_>, login: Option<Login<'_>>, now_ms: i64) -> Option<Value> {
        let all_used = |one: &ShownWindow<'_>| {
            let full = one.window.used.is_some_and(|used| used >= 100.0);
            one.fresh && (one.state == "hard_limit" || full)
        };
        let mut full: Vec<ShownWindow<'_>> = self.shown(login, now_ms);
        full.retain(all_used);
        let block = self.block.as_ref().filter(|b| {
            let at = self.authoritative_ms.unwrap_or(0);
            now_ms - at <= WINDOW_FRESH_MS
                && !self.done_ms.is_some_and(|d| d > at && d <= now_ms)
                && !b["resets_at"]
                    .as_str()
                    .and_then(from_text)
                    .is_some_and(|end| now_ms >= end)
                && login.is_none_or(|l| {
                    self.row
                        .as_ref()
                        .is_some_and(|r| r.account.as_deref() == l.account)
                })
        });
        let first_said = full
            .iter()
            .map(|one| one.window.observed_at_ms)
            .min()
            .unwrap_or(now_ms);
        // A turn that completed after the first of it was said: what still counts is what
        // was said after that turn.
        let since = |done: &i64| *done > first_said && *done <= now_ms;
        if let Some(done) = self.done_ms.filter(since) {
            full.retain(|one| one.window.observed_at_ms >= done);
        }
        // The account serves again when the last of its used-up windows begins anew; one
        // that does not say when makes that unknown.
        let unsaid = full.iter().find(|one| one.window.resets_at.is_none());
        let reset_ms = |one: &ShownWindow<'_>| {
            let said = one.window.resets_at.as_deref();
            said.and_then(from_text).unwrap_or(0)
        };
        let mut last: Option<&ShownWindow<'_>> = None;
        for one in &full {
            if last.is_none_or(|kept| reset_ms(one) > reset_ms(kept)) {
                last = Some(one);
            }
        }
        let Some(named) = unsaid.or(last) else {
            return block.map(|b| json!({"state":"exhausted","provider_id":tool.provider,"reason":b["reason"],"window":"unknown","resets_at":b["resets_at"],"observed_at":null}));
        };
        Some(json!({
            "state": "exhausted",
            "provider_id": tool.provider,
            "reason": block.map_or(json!("usage_limit"),|b| b["reason"].clone()),
            "window": named.kind,
            "resets_at": named.window.resets_at.clone().or_else(|| block.and_then(|b| text(&b["resets_at"]))),
            "observed_at": moment(named.window.observed_at_ms),
        }))
    }

    /// How much of a window of the account the Host is on is used, in percent, as it is shown:
    /// none for a window of which that was not said (a limit that a turn failed for).
    pub fn used_of(&self, login: Option<Login<'_>>, now_ms: i64, kind: &str) -> Option<f64> {
        let shown = self.shown(login, now_ms);
        shown.iter().find(|one| one.kind == kind)?.window.used
    }

    /// Whether the account the Host is on stands near a limit of its usage, and what an
    /// agent's row says of its tool then (`crate::quota_near`): of the five hours and of the
    /// week as they are shown, the most used among those that stand near. On no login that can
    /// be named (another kind of login, or none), what was said of an account is not known to
    /// be of the one in use: only a fresh word counts then.
    pub fn near(&self, tool: Tool<'_>, login: Option<Login<'_>>, now_ms: i64) -> Option<Value> {
        let shown = self.shown(login, now_ms);
        let windows = shown
            .iter()
            .filter(|one| one.kind != "unknown" && (login.is_some() || one.fresh))
            .filter_map(|one| {
                Some(crate::quota_near::Window {
                    kind: one.kind,
                    used: one.window.used?,
                    resets_at: one.window.resets_at.as_deref(),
                    fresh: one.fresh,
                    observed_at_ms: one.window.observed_at_ms,
                })
            });
        crate::quota_near::nearest(tool.provider, windows, now_ms)
    }

    /// All known quota windows for this tool's account (even below the `near` threshold),
    /// for the composer meter (issue 869).
    pub fn windows_meter(&self, tool: Tool<'_>, login: Option<Login<'_>>, now_ms: i64) -> Option<Value> {
        let shown = self.shown(login, now_ms);
        let windows: Vec<Value> = shown
            .iter()
            .filter(|one| one.kind != "unknown" && (login.is_some() || one.fresh))
            .filter_map(|one| {
                let used = one.window.used?;
                let resets_at = one
                    .window
                    .resets_at
                    .as_deref()
                    .and_then(from_text)
                    .map(moment);
                Some(json!({
                    "window": one.kind,
                    "used_percentage": used,
                    "resets_at": resets_at,
                }))
            })
            .collect();
        if windows.is_empty() {
            return None;
        }
        Some(json!({
            "provider_id": tool.provider,
            "windows": windows,
        }))
    }

    /// The tool's row (`_response_row`). It says when the record was seen and is fresh for
    /// an hour from then. (The Python Host's row keeps the time of the last whole reading of
    /// the account, and a Host that is given only records that are none says 1970 and stale.)
    fn row(&self, tool: &str, now_ms: i64) -> Value {
        let Some(row) = &self.row else {
            if let Some(at) = self.authoritative_ms {
                return json!({"backend":tool,"used_percentage":null,"resets_at":null,"source":"codex-usage-endpoint","fetched_at":moment(at),"freshness":"unknown","error":self.error,"windows":{}});
            }
            return json!({
                "backend": tool,
                "used_percentage": null,
                "resets_at": null,
                "source": "none",
                "fetched_at": null,
                "freshness": "unknown",
                "error": "no data captured",
                "windows": {},
            });
        };
        let fetched = self.authoritative_ms.unwrap_or(row.seen_at_ms);
        let freshness = if row.used.is_null() {
            "unknown"
        } else if now_ms - fetched <= ROW_FRESH_MS {
            "fresh"
        } else {
            "stale"
        };
        let named = |(name, window): &(&String, &Value)| {
            ROW_WINDOWS.contains(&name.as_str()) && window.is_object()
        };
        let windows: Map<String, Value> = row
            .windows
            .iter()
            .filter(named)
            .map(|(name, window)| (name.clone(), window.clone()))
            .collect();
        json!({
            "backend": tool,
            "used_percentage": row.used,
            "resets_at": if row.resets_at.is_empty() { Value::Null } else { json!(row.resets_at) },
            "source": if self.authoritative_ms.is_some() {"codex-usage-endpoint"} else {SOURCE},
            "fetched_at": moment(fetched),
            "freshness": freshness,
            "error": self.error,
            "windows": windows,
        })
    }
}

/// Where the tool's row says its figures are from: the tool's own record of its turns.
pub const SOURCE: &str = "codex-rollout";

/// What is told of an episode.
pub(super) struct Told<'a> {
    pub(super) kind: &'a str,
    pub(super) threshold_id: Option<&'a str>,
    pub(super) used: Option<f64>,
    pub(super) resets_at: Option<&'a str>,
    pub(super) freshness: &'a str,
    pub(super) source_kind: &'a str,
}

impl<'a> Told<'a> {
    /// Something the tool itself said just now.
    pub(super) fn of(
        kind: &'a str,
        threshold_id: Option<&'a str>,
        used: f64,
        resets_at: Option<&'a str>,
    ) -> Self {
        Self {
            kind,
            threshold_id,
            used: Some(used),
            resets_at,
            freshness: "fresh",
            source_kind: "provider_reported",
        }
    }
}

/// A text that is there and not empty.
pub(super) fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|said| !said.is_empty())
        .map(str::to_string)
}

const DAY_S: i64 = 86_400;

/// A moment in milliseconds as text: to the second, in UTC.
pub fn moment(ms: i64) -> String {
    let second = ms.div_euclid(1_000);
    let (days, rest) = (second.div_euclid(DAY_S), second.rem_euclid(DAY_S));
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted.div_euclid(146_097), shifted.rem_euclid(146_097));
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let (hour, minute, of_minute) = (rest / 3_600, rest % 3_600 / 60, rest % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{of_minute:02}Z")
}

/// A moment written as a date and a time of day (`2030-03-17T21:46:40Z`, with or without
/// parts of a second, in UTC or with how far from it), in milliseconds. `None` for a text
/// that is no such moment: when a window begins anew is then not known.
pub fn from_text(written: &str) -> Option<i64> {
    let written = written.trim();
    let (date, rest) = written.split_once(['T', ' '])?;
    let mut parts = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    // The time of day, and how far the clock it is read off is from UTC.
    let (clock, ahead_s) = match rest.strip_suffix('Z') {
        Some(clock) => (clock, 0),
        None => match rest.rfind(['+', '-']) {
            Some(at) => {
                let (hours, minutes) = rest[at + 1..].split_once(':')?;
                let far = hours.parse::<i64>().ok()? * 3_600 + minutes.parse::<i64>().ok()? * 60;
                (
                    &rest[..at],
                    if rest[at..].starts_with('-') {
                        -far
                    } else {
                        far
                    },
                )
            }
            None => (rest, 0),
        },
    };
    let (whole, part) = clock.split_once('.').unwrap_or((clock, ""));
    let mut of_day = whole.splitn(3, ':').map(str::parse::<i64>);
    let (hour, minute) = (of_day.next()?.ok()?, of_day.next()?.ok()?);
    let second = of_day.next().and_then(Result::ok).unwrap_or(0);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let ms = part.chars().take(3).collect::<String>();
    let ms = format!("{ms:0<3}").parse::<i64>().ok()?;
    // Days since 1970 of that date (the rule of dates into days).
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some((days * DAY_S + hour * 3_600 + minute * 60 + second - ahead_s) * 1_000 + ms)
}

