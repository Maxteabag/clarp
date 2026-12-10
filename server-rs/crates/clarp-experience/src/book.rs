//! Findings book state machine: open/update/1h-retold-dedup/clear transitions,
//! bounded cleared-row retention, daily summary scheduling, and text report formatting.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::backends::{BACKEND_FAILURES_KIND, Ended};
use crate::settings::ExperienceSettings;

/// Milliseconds in one day.
pub const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
/// Milliseconds in one hour.
pub const HOUR_MS: i64 = 60 * 60 * 1_000;
/// Maximum cleared findings retained in the book.
pub const MAX_CLEARED: usize = 2_000;
/// Maximum character length stored in a finding's detail string.
pub const DETAIL_CHARS: usize = 2_000;
/// Maximum notification delivery attempts before giving up on a non-summary notice.
pub const MAX_DELIVERY_ATTEMPTS: u32 = 10;

/// Unique key identifying a finding: `(kind, subject)`.
pub type Key = (String, String);

/// A finding that re-notifies when its detail changes while open (at most hourly).
pub fn is_retold_kind(kind: &str) -> bool {
    kind.starts_with("scroll_flash_") || kind == BACKEND_FAILURES_KIND
}

/// A finding whose subject is a paired device.
pub fn is_device_kind(kind: &str) -> bool {
    kind.starts_with("app_crash_") || kind.starts_with("scroll_flash_")
}

/// Formats an agent label as `"Name (session)"` or `"session"` when unnamed/identical.
pub fn agent_label(name: &str, session: &str) -> String {
    if name.is_empty() || name == session {
        session.to_owned()
    } else {
        format!("{name} ({session})")
    }
}

/// Observations collected in a single experience-watch pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Seen {
    pub found: BTreeMap<Key, String>,
    pub unavailable: BTreeSet<Key>,
    pub unavailable_kinds: BTreeSet<&'static str>,
}

impl Seen {
    pub fn add(&mut self, kind: &str, subject: &str, detail: String) {
        self.found
            .insert((kind.to_owned(), subject.to_owned()), detail);
    }

    pub fn missing(&mut self, kind: &str, subject: &str) {
        self.unavailable
            .insert((kind.to_owned(), subject.to_owned()));
    }
}

/// One persistent finding row in the experience-watch book.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub id: u64,
    pub kind: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub count: u64,
    pub detail: String,
    pub cleared_at: Option<i64>,
    pub notified_open: Vec<String>,
    pub notified_clear: Vec<String>,
    /// When its recipients were last told of it, for a finding told again while open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_told: Option<i64>,
    /// It changed since they were last told.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untold: bool,
}

impl Row {
    pub fn subject_label(&self) -> String {
        if let Some(session) = self.agent_session.as_deref() {
            let agent = agent_label(self.agent_name.as_deref().unwrap_or_default(), session);
            return if self.kind == "release" {
                format!("{} ({agent})", self.subject)
            } else {
                agent
            };
        }
        self.device_name.as_ref().map_or_else(
            || self.subject.clone(),
            |name| format!("{name} ({})", self.subject),
        )
    }
}

/// Kind of notification owed for a finding transition or daily summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Notice {
    Open(u64),
    Clear(u64),
    Summary(String),
    /// What changed of an open finding, at the moment it was told.
    Update(u64, i64),
}

/// Queued notification awaiting delivery with deterministic idempotency ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owed {
    pub notice: Notice,
    pub to: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Owed {
    pub fn message_id(&self) -> String {
        let step = match &self.notice {
            Notice::Open(id) => format!("open-{id}"),
            Notice::Clear(id) => format!("clear-{id}"),
            Notice::Summary(day) => format!("daily-{day}"),
            Notice::Update(id, at) => format!("update-{id}-{at}"),
        };
        format!("experience-watch-{step}-{}", self.to.replace('@', "-at-"))
    }
}

/// Persistent findings book and turn-end ring.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    pub rows: Vec<Row>,
    pub owed: Vec<Owed>,
    pub next: u64,
    pub summary_date: String,
    /// The turns that ended on this Host in the last two hours.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<Ended>,
}

impl Book {
    /// Reconciles newly observed findings against open rows, queuing open/update/clear/daily
    /// notices and pruning cleared history older than 7 days or beyond [`MAX_CLEARED`].
    pub fn reconcile_with(
        &mut self,
        mut seen: Seen,
        settings: &ExperienceSettings,
        now: i64,
        summary_day: Option<String>,
        mut refresh_subject: impl FnMut(&mut Row),
        format_clock: impl Fn(i64) -> String,
    ) {
        for row in &mut self.rows {
            refresh_subject(row);
            if row.cleared_at.is_some() {
                continue;
            }
            let key = (row.kind.clone(), row.subject.clone());
            if let Some(detail) = seen.found.remove(&key) {
                row.last_seen = now;
                row.count = row.count.saturating_add(1);
                let detail: String = detail.chars().take(DETAIL_CHARS).collect();
                if is_retold_kind(&row.kind) {
                    row.untold |= detail != row.detail;
                    let last = row.last_told.unwrap_or(row.first_seen);
                    if row.untold && now.saturating_sub(last) >= HOUR_MS {
                        row.untold = false;
                        row.last_told = Some(now);
                        let text = format!(
                            "Experience watch: {} still open for {} at {}. {} (clarp-admin experience --open)",
                            row.kind,
                            row.subject_label(),
                            format_clock(now),
                            detail,
                        );
                        for to in settings.recipients(&row.kind) {
                            self.owed.push(Owed {
                                notice: Notice::Update(row.id, now),
                                to,
                                text: text.clone(),
                                attempts: 0,
                            });
                        }
                    }
                }
                row.detail = detail;
            } else if !seen.unavailable.contains(&key)
                && !seen.unavailable_kinds.contains(row.kind.as_str())
            {
                row.cleared_at = Some(now);
                let text = format!(
                    "Experience watch: {} cleared for {} at {} (open since {}, seen {}x).",
                    row.kind,
                    row.subject_label(),
                    format_clock(now),
                    format_clock(row.first_seen),
                    row.count,
                );
                for to in settings.recipients(&row.kind) {
                    self.owed.push(Owed {
                        notice: Notice::Clear(row.id),
                        to,
                        text: text.clone(),
                        attempts: 0,
                    });
                }
            }
        }
        for ((kind, subject), detail) in seen.found {
            self.next = self.next.saturating_add(1);
            let mut row = Row {
                id: self.next,
                kind,
                subject,
                device_name: None,
                agent_id: None,
                agent_name: None,
                agent_session: None,
                first_seen: now,
                last_seen: now,
                count: 1,
                detail: detail.chars().take(DETAIL_CHARS).collect(),
                cleared_at: None,
                notified_open: Vec::new(),
                notified_clear: Vec::new(),
                last_told: Some(now),
                untold: false,
            };
            refresh_subject(&mut row);
            let text = format!(
                "Experience watch: {} opened for {} at {}. {} (clarp-admin experience --open)",
                row.kind,
                row.subject_label(),
                format_clock(now),
                row.detail,
            );
            for to in settings.recipients(&row.kind) {
                self.owed.push(Owed {
                    notice: Notice::Open(row.id),
                    to,
                    text: text.clone(),
                    attempts: 0,
                });
            }
            self.rows.push(row);
        }
        let mut kept = 0;
        self.rows
            .sort_unstable_by_key(|row| std::cmp::Reverse((row.cleared_at, row.id)));
        self.rows.retain(|row| {
            if let Some(cleared) = row.cleared_at {
                kept += 1;
                cleared >= now.saturating_sub(7 * DAY_MS) && kept <= MAX_CLEARED
            } else {
                true
            }
        });
        self.daily(settings, summary_day, now, format_clock);
    }

    fn daily(
        &mut self,
        settings: &ExperienceSettings,
        day: Option<String>,
        now: i64,
        format_clock: impl Fn(i64) -> String,
    ) {
        self.owed.retain(
            |owed| !matches!(&owed.notice, Notice::Summary(date) if day.as_ref() != Some(date)),
        );
        let Some(day) = day else { return };
        if self.summary_date == day
            || self
                .owed
                .iter()
                .any(|owed| matches!(&owed.notice, Notice::Summary(date) if date == &day))
        {
            return;
        }
        let since = now.saturating_sub(DAY_MS);
        let opened = self
            .rows
            .iter()
            .filter(|row| row.first_seen >= since)
            .count();
        let cleared = self
            .rows
            .iter()
            .filter(|row| row.cleared_at.is_some_and(|at| at >= since))
            .count();
        let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
        for row in self.rows.iter().filter(|row| row.cleared_at.is_none()) {
            *kinds.entry(&row.kind).or_default() += 1;
        }
        let open = kinds.values().sum::<usize>();
        let kinds = kinds
            .into_iter()
            .map(|(kind, count)| format!("{kind} {count}"))
            .collect::<Vec<_>>()
            .join(", ");
        let detail = if kinds.is_empty() {
            String::new()
        } else {
            format!(" ({kinds})")
        };
        self.owed.push(Owed {
            notice: Notice::Summary(day),
            to: settings.front_desk.clone(),
            text: format!(
                "Experience watch, last 24 h through {}: {opened} opened, {cleared} cleared, {open} still open{detail}. clarp-admin experience --since 24h",
                format_clock(now),
            ),
            attempts: 0,
        });
    }

    /// Marks an owed notification as delivered.
    pub fn told(&mut self, owed: Owed) {
        let (id, clearing) = match owed.notice {
            Notice::Summary(day) => {
                self.summary_date = day;
                return;
            }
            Notice::Open(id) => (id, false),
            Notice::Clear(id) => (id, true),
            Notice::Update(..) => return,
        };
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
            let recipients = if clearing {
                &mut row.notified_clear
            } else {
                &mut row.notified_open
            };
            if !recipients.contains(&owed.to) {
                recipients.push(owed.to);
            }
        }
    }

    /// Filters and sorts findings for `clarp-admin experience`.
    pub fn filter_rows(self, since: i64, only_open: bool, limit: usize) -> Vec<Row> {
        let mut rows = self
            .rows
            .into_iter()
            .filter(|row| row.last_seen >= since && (!only_open || row.cleared_at.is_none()))
            .collect::<Vec<_>>();
        rows.sort_unstable_by_key(|row| std::cmp::Reverse((row.last_seen, row.id)));
        rows.truncate(limit);
        rows
    }
}

/// Formats the plain-text `clarp-admin experience` summary output.
pub fn format_text_report(
    rows: &[Row],
    settings: &ExperienceSettings,
    format_clock: impl Fn(i64) -> String,
) -> String {
    let enabled = if settings.enabled { "on" } else { "off" };
    let mut lines = vec![format!(
        "experience watch: {enabled}, every {}s; {} finding(s)",
        settings.interval.as_secs(),
        rows.len(),
    )];
    for row in rows {
        let state = if row.cleared_at.is_none() {
            "OPEN"
        } else {
            "cleared"
        };
        let told = |to: &[String]| {
            if to.is_empty() {
                "-".to_owned()
            } else {
                to.join(", ")
            }
        };
        let cleared = row
            .cleared_at
            .map(|at| format!(", cleared {}", format_clock(at)))
            .unwrap_or_default();
        lines.push(format!(
            "  {state:<7} {:<18} {:<28} since {}, last {}{cleared}, seen {}x, told on open {}, on clear {}\n          {}",
            row.kind,
            row.subject_label(),
            format_clock(row.first_seen),
            format_clock(row.last_seen),
            row.count,
            told(&row.notified_open),
            told(&row.notified_clear),
            row.detail,
        ));
    }
    lines.join("\n")
}
