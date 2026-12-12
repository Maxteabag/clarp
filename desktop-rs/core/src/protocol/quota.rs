//! Composer quota lines use the session label when the service is managed.
// i18n-screen: composer
use super::{Agent, DateTime, Object, Utc, backend_name, json, parse_iso_date};
use crate::tr;
use crate::catalog::Tier;
use serde_json::Value;

impl Agent {
    /// The warning shown above the composer before a send; empty when the
    /// provider is usable or the Host is too old to say. Advisory only.
    pub fn quota_notice(&self, now: DateTime<Utc>) -> String {
        self.quota_notice_for(now, None, &[])
    }

    pub fn quota_notice_for(&self, now: DateTime<Utc>, tier: Option<&str>, tiers: &[Tier]) -> String {
        if self.backend_quota.is_empty() || self.busy {
            return String::new();
        }
        let quota = &self.backend_quota;
        let provider = json::string(quota, "provider_id");
        let name = tier.map(str::to_owned).unwrap_or_else(|| provider_name(&provider));
        let credits = json::string(quota, "reason") == "credits_depleted";
        let mut text = if credits {
            // i18n: warning above the composer: the backend's workspace has no credits left; {} is the backend's name (Codex, Claude)
            tr!("{} workspace is out of credits", name)
        } else {
            // i18n: warning above the composer: the backend's account used its quota; {} is the backend's name (Codex, Claude)
            tr!("{} is out of quota", name)
        };
        if let Some(wait) = reset_wait(quota, now) {
            text += "  ·  ";
            text += &if credits {
                // i18n: warning above the composer, after "out of credits": when the included usage comes back; {} is a duration ("2h 5m")
                tr!("included usage resets in {}", wait)
            } else {
                // i18n: warning above the composer, after "out of quota": when the quota comes back; {} is a duration ("2h 5m")
                tr!("resets in {}", wait)
            };
        }
        let fallback = json::string(quota, "fallback_model");
        text += "  ·  ";
        if fallback.is_empty() {
            // i18n: warning above the composer: a message sent now will probably not get an answer
            text += &tr!("a message will likely fail");
        } else {
            let fallback = if tier.is_some() {
                crate::catalog::tier_label(tiers, &fallback, "")
            } else {
                fallback
            };
            // i18n: warning above the composer: the message will use another model instead; {} is that model's name
            text += &tr!("runs on {}", fallback);
        }
        text
    }
}

impl Agent {
    /// The composer meter's account part: the tool's limit when it is
    /// near ("Claude 86% · resets in 2h 5m") or used up ("Claude limit
    /// reached · resets in 2h 5m"), and whether it is used up. None while
    /// the account has room or the Host does not say.
    pub fn quota_meter(&self, now: DateTime<Utc>) -> Option<(String, bool)> {
        self.quota_meter_for(now, None)
    }

    pub fn quota_meter_for(&self, now: DateTime<Utc>, tier: Option<&str>) -> Option<(String, bool)> {
        let (quota, exhausted) = if !self.backend_quota.is_empty() {
            (&self.backend_quota, true)
        } else if !self.quota_near.is_empty() {
            (&self.quota_near, false)
        } else {
            return None;
        };
        let provider = json::string(quota, "provider_id");
        let name = tier.map(str::to_owned).unwrap_or_else(|| provider_name(&provider));
        let used = quota.get("used_percentage").and_then(Value::as_f64);
        let mut text = if exhausted {
            if json::string(quota, "reason") == "credits_depleted" {
                // i18n: composer meter: the backend has no credits left; {} is the backend's name (Codex, Claude)
                tr!("{} out of credits", name)
            } else {
                // i18n: composer meter: the backend's usage limit is used up; {} is the backend's name (Codex, Claude)
                tr!("{} limit reached", name)
            }
        } else {
            match used {
                // i18n: composer meter: how much of the usage limit is used; {0} is the backend's name, {1} the percentage number (without %)
                Some(used) => tr!("{0} {1}% used", name, used.floor().clamp(0.0, 99.0) as i64),
                // i18n: composer meter: the backend is close to its usage limit; {} is the backend's name
                None => tr!("{} near its limit", name),
            }
        };
        if let Some(wait) = reset_wait(quota, now) {
            text += " · ";
            // i18n: composer meter, after the limit: when the quota comes back; {} is a duration ("2h 5m")
            text += &tr!("resets in {}", wait);
        }
        Some((text, exhausted))
    }
}

/// A provider id as the user knows it.
fn provider_name(provider: &str) -> String {
    if provider.is_empty() {
        // i18n: composer warning and meter, in place of a backend's name when the Host names none
        tr!("This backend")
    } else {
        backend_name(provider).to_owned()
    }
}

/// How long until the quota row's `resets_at` ("5d 5h", "2h 5m"), or None
/// when it gave none or it has passed.
fn reset_wait(quota: &Object, now: DateTime<Utc>) -> Option<String> {
    let reset = parse_iso_date(&json::string(quota, "resets_at")).filter(|r| *r > now)?;
    let seconds = (reset - now).num_seconds();
    use crate::i18n::{self, format};
    let tag = i18n::current();
    let n = |v: i64| format::number(tag, v);
    Some(if seconds >= 86_400 {
        format::span(tag, format::Span::DaysHours, &n(seconds / 86_400), &n((seconds % 86_400) / 3_600))
    } else {
        format::span(tag, format::Span::HoursMinutes, &n(seconds / 3_600), &n((seconds % 3_600) / 60))
    })
}
