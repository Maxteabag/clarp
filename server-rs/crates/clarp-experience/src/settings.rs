//! Experience-watch thresholds, recipient routing, duration parsing, and recipient addressing.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;

/// Parsed owner settings for the experience watcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperienceSettings {
    pub enabled: bool,
    pub interval: Duration,
    pub summary_hour: i8,
    pub front_desk: String,
    /// Who owns each kind of finding: a session of this Host, or `session@host` for an agent of
    /// a paired Host.
    pub owners: BTreeMap<String, Vec<String>>,
    pub wait_ms: i64,
    pub wait_count: usize,
    pub stuck_ms: i64,
    pub crash_events: usize,
    pub window_ms: i64,
    pub failed_sends: usize,
    pub card_age_ms: i64,
    pub release_hold_ms: i64,
    pub release_kinds: BTreeSet<String>,
}

impl Default for ExperienceSettings {
    fn default() -> Self {
        Self::from_json_section(None)
    }
}

impl ExperienceSettings {
    /// Parses settings from a JSON-serialized `[experience_watch]` section (or defaults if `None`).
    pub fn from_json_section(section: Option<&Value>) -> Self {
        let field = |key: &str| section.and_then(|section| section.get(key));
        let number = |value: Option<&Value>, default: i64| {
            value
                .and_then(Value::as_i64)
                .filter(|n| *n >= 0)
                .unwrap_or(default)
        };
        let thresholds =
            |key: &str, default| number(field("thresholds").and_then(|t| t.get(key)), default);
        let count =
            |key: &str, default| usize::try_from(thresholds(key, default)).unwrap_or(usize::MAX);
        let front_desk = field("front_desk")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let owners = field("owners")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(kind, named)| {
                let named: Vec<&str> = match named {
                    Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
                    other => other.as_str().into_iter().collect(),
                };
                let named: Vec<String> = named
                    .into_iter()
                    .map(str::trim)
                    .filter(|session| !session.is_empty())
                    .map(str::to_owned)
                    .collect();
                (kind.clone(), named)
            })
            .filter(|(_, named)| !named.is_empty())
            .collect();
        let release_kinds = field("release_kinds")
            .and_then(Value::as_array)
            .map_or_else(
                || ["check", "test"].into_iter().map(str::to_owned).collect(),
                |items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                },
            );
        let interval_seconds = number(field("interval_seconds"), 300).max(30);
        Self {
            enabled: field("enabled").and_then(Value::as_bool) == Some(true),
            interval: Duration::from_secs(u64::try_from(interval_seconds).unwrap_or(300)),
            summary_hour: i8::try_from(number(field("summary_hour"), 9))
                .ok()
                .filter(|n| *n < 24)
                .unwrap_or(9),
            front_desk,
            owners,
            wait_ms: thresholds("wait_seconds", 60).saturating_mul(SECOND),
            wait_count: count("wait_count", 1),
            stuck_ms: thresholds("queue_stuck_seconds", 600).saturating_mul(SECOND),
            crash_events: count("crash_events", 10),
            window_ms: thresholds("window_minutes", 15)
                .saturating_mul(MINUTE)
                .max(interval_seconds.saturating_mul(SECOND)),
            failed_sends: count("failed_sends", 1),
            card_age_ms: thresholds("card_age_hours", 24).saturating_mul(HOUR),
            release_hold_ms: thresholds("release_hold_minutes", 10).saturating_mul(MINUTE),
            release_kinds,
        }
    }

    pub fn window_start(&self, now: i64, previous: i64) -> i64 {
        now.saturating_sub(self.window_ms).min(previous)
    }

    /// Resolves ordered, deduplicated recipients for a finding `kind` (exact owner, family
    /// fallback, scroll-flash → app-crash owner fallback, plus `front_desk`).
    pub fn recipients(&self, kind: &str) -> Vec<String> {
        let family = if kind.starts_with("app_crash_") {
            "app_crash"
        } else if kind.starts_with("scroll_flash_") {
            "scroll_flash"
        } else if matches!(kind, "wait" | "sends" | "stall") {
            "queue"
        } else {
            ""
        };
        let app_owner = kind.strip_prefix("scroll_flash_").and_then(|platform| {
            self.owners
                .get(&format!("app_crash_{platform}"))
                .or_else(|| self.owners.get("app_crash"))
        });
        let mut all: Vec<String> = Vec::new();
        for owner in self
            .owners
            .get(kind)
            .or_else(|| self.owners.get(family))
            .or(app_owner)
            .into_iter()
            .flatten()
        {
            if !all.contains(owner) {
                all.push(owner.clone());
            }
        }
        if !self.front_desk.is_empty() && !all.contains(&self.front_desk) {
            all.push(self.front_desk.clone());
        }
        all
    }
}

/// Converts an optional positive `stalled_turn_minutes` setting to milliseconds (default 10m).
pub fn stalled_after_ms_from_minutes(minutes: Option<i64>) -> i64 {
    minutes
        .filter(|minutes| *minutes > 0)
        .unwrap_or(10)
        .saturating_mul(60_000)
}

/// Parses a human CLI duration such as `30s`, `15m`, `1h`, `2d` (or bare seconds) into ms.
pub fn parse_duration_ms(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let (value, scale) = match raw.as_bytes().last()?.to_ascii_lowercase() {
        b's' => (&raw[..raw.len() - 1], 1_000),
        b'm' => (&raw[..raw.len() - 1], 60_000),
        b'h' => (&raw[..raw.len() - 1], 3_600_000),
        b'd' => (&raw[..raw.len() - 1], 86_400_000),
        _ => (raw, 1_000),
    };
    let value: i64 = value.parse().ok()?;
    (value >= 0).then_some(value.saturating_mul(scale))
}

/// Splits a recipient into `(session, Some(host))` for `session@host`, or `(to, None)` locally.
pub fn parse_recipient_address(to: &str) -> (&str, Option<&str>) {
    match to.rsplit_once('@') {
        Some((session, host)) if !session.is_empty() && !host.is_empty() => (session, Some(host)),
        _ => (to, None),
    }
}
