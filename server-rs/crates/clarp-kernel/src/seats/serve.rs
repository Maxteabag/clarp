use serde_json::{Map, Value, json};

use super::*;

#[derive(Debug, Clone, Copy)]
pub struct Acted<'a> {
    /// The switcher's decision: `action`, `active`, `target`, `reason`.
    pub decision: &'a Value,
    /// `automatic` or `notify`.
    pub mode: &'a str,
    /// Whether the switch it decided on was made.
    pub switched: bool,
    pub now: i64,
    pub floor_pct: &'a Value,
    pub cadence_s: &'a Value,
    pub next_due_at: &'a Value,
}

/// The switcher's branch as a kind and a reason out of the closed list; `None` for a branch
/// it does not have (`_kind`).
pub(super) fn branch(decision: &Value, mode: &str, switched: bool) -> Option<(&'static str, &'static str)> {
    match decision["action"].as_str() {
        Some("switch") if mode != "automatic" => Some(("would_switch", "below_floor")),
        Some("switch") if switched => Some(("switched", "below_floor")),
        Some("switch") => Some(("failed", "switch_failed")),
        Some("noop") => Some(("noop", "already_ok")),
        Some("exhausted") => Some(("exhausted", "no_better_account")),
        _ => {
            // Of a skip the switcher writes one of two fixed sentences.
            let reason = if crate::python::truthy(&decision["reason"]) {
                written(&decision["reason"])
            } else {
                String::new()
            };
            if reason == "Hotseat reports no account in use" {
                Some(("skipped", "no_active_account"))
            } else if reason.ends_with(": quota unknown") {
                Some(("skipped", "quota_unknown"))
            } else {
                None
            }
        }
    }
}

/// The kind and the label of a window of Codex from the tool's name for it: `<limit> [tier]
/// <span>`, where the account's own limit carries the provider's name (`_codex_kind`).
pub(crate) fn codex_kind(provider: &str, label: &str) -> Option<(String, String)> {
    let lowered = label.to_lowercase();
    let words: Vec<&str> = lowered
        .split(crate::python::blank)
        .filter(|word| !word.is_empty())
        .collect();
    let (first, last) = (*words.first()?, *words.last()?);
    let span = match last {
        "5-hour" => Some("5h"),
        "weekly" => Some("7d"),
        _ => None,
    };
    if first == provider {
        let span = span?;
        let shown = if span == "5h" { "5-hour" } else { "weekly" };
        return Some((span.to_string(), shown.to_string()));
    }
    let family = family(&json!(first))?;
    let of = match span {
        Some("5h") => "5-hour",
        Some(_) => "weekly",
        None => "window",
    };
    Some((
        format!("model:{family}"),
        format!("{} {of}", capitalized(family)),
    ))
}

/// Why a window's reset will not free the account, out of the tool's closed reasons; none
/// where it says none (`_no_reset`).
pub(super) fn no_reset(value: &Value) -> Option<&'static str> {
    let said = crate::python::strip(value.as_str()?);
    match said {
        "" => None,
        "no credits" => Some("no_credits"),
        "spend cap" => Some("spend_cap"),
        _ => Some("other"),
    }
}

/// What was last known good is carried to the very same account, never by its alias
/// (`_merge`).
pub(super) fn merge(previous: Option<&Value>, accounts: Value, _observed_at: i64) -> Vec<Value> {
    let before: Vec<&Value> = previous
        .and_then(|kept| kept["accounts"].as_array())
        .into_iter()
        .flatten()
        .filter(|account| account.is_object())
        .collect();
    let mut merged = Vec::new();
    for mut account in accounts.as_array().cloned().unwrap_or_default() {
        // Of two kept under one identity the later counts, as a table of them would have it.
        let prior = before
            .iter()
            .rev()
            .find(|kept| kept["identity"] == account["identity"]);
        let failed = account
            .as_object_mut()
            .and_then(|fields| fields.remove("failed"));
        if failed == Some(json!(true)) && account.get("no_reset").is_some() {
            // What a failed row says of the reset is no sample either.
            account["no_reset"] = prior.map_or(Value::Null, |prior| prior["no_reset"].clone());
        }
        let mut kept: Vec<&Value> = Vec::new();
        for window in prior
            .and_then(|prior| prior["windows"].as_array())
            .into_iter()
            .flatten()
        {
            let good = window.is_object()
                && !window["used"].is_null()
                && int_ms(&window["observed_at"]).is_some();
            if !good {
                continue;
            }
            match kept.iter_mut().find(|held| held["kind"] == window["kind"]) {
                Some(held) => *held = window,
                None => kept.push(window),
            }
        }
        let own = account["windows"].as_array().cloned().unwrap_or_default();
        let windows: Vec<Value> = if numbers(&own) {
            // Kind by kind: a new number wins, none keeps what was last known good.
            let carried = |window: Value| {
                let held = kept.iter().find(|held| held["kind"] == window["kind"]);
                match held {
                    Some(held) if window["used"].is_null() => (*held).clone(),
                    _ => window,
                }
            };
            own.into_iter().map(carried).collect()
        } else if kept.is_empty() {
            own
        } else {
            // The row had no number at all: every window that was last known good stays.
            kept.into_iter().cloned().collect()
        };
        let good = windows
            .iter()
            .filter(|window| !window["used"].is_null())
            .filter_map(|window| window["observed_at"].as_i64());
        account["last_good_observed_at"] = json!(good.max());
        account["windows"] = json!(windows);
        merged.push(account);
    }
    merged
}

pub(crate) fn stale_after_ms(cadence_s: Option<i64>) -> i64 {
    (2 * cadence_s.filter(|cadence| *cadence > 0).unwrap_or(0)).max(STALE_FLOOR_S) * 1000
}

pub(super) fn served_window(window: &Value, stale: bool, served_at: i64, no_reset: bool) -> Value {
    let mut used = ratio(&window["used"]);
    let mut stale = stale;
    // A reset that will not free the account is never told: none means not known.
    let resets_at = int_ms(&window["resets_at"]).filter(|_| !no_reset);
    let observed = int_ms(&window["observed_at"]);
    if let Some(reset) = resets_at
        && reset <= served_at
        && observed.is_none_or(|observed| observed < reset)
    {
        // Not known since the reset: no window that is all used.
        (used, stale) = (None, true);
    }
    let remaining = used.and_then(|used| format!("{:.4}", 1.0 - used).parse::<f64>().ok());
    json!({
        "kind": window["kind"], "label": window["label"], "used_ratio": used,
        "remaining_ratio": remaining, "resets_at": resets_at, "observed_at": observed,
        "stale": stale, "source": "hotseat-cli",
    })
}

pub(super) fn served_account(account: &Value, source_failed: bool, stale_after: i64, served_at: i64) -> Value {
    let states = ["ok", "exhausted", "auth_error", "unknown"];
    let mut state = account["state"]
        .as_str()
        .filter(|state| states.contains(state))
        .unwrap_or("unknown");
    let mut code = account["error_code"]
        .as_str()
        .filter(|code| ERROR_CODES.contains(code));
    // Each window by its own age; a source that failed, or this row's own error, is stale.
    let failed = source_failed || matches!(code, Some("provider_error" | "auth_error"));
    let no_reset = crate::python::truthy(&account["no_reset"]);
    let mut windows = Vec::new();
    for window in account["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_WINDOWS)
    {
        if !window.is_object() {
            continue;
        }
        let observed = int_ms(&window["observed_at"]);
        let stale = failed || observed.is_none_or(|observed| served_at - observed > stale_after);
        windows.push(served_window(window, stale, served_at, no_reset));
    }
    let reset_passed = |window: &Value| {
        let reset = window["resets_at"].as_i64();
        window["used_ratio"].is_null() && reset.is_some_and(|reset| reset <= served_at)
    };
    if state == "exhausted" && !no_reset && windows.iter().any(reset_passed) {
        // A reset passed since it was seen used up, and that reset frees it.
        (state, code) = ("unknown", None);
    }
    if state == "ok"
        && !windows.is_empty()
        && windows.iter().all(|window| window["used_ratio"].is_null())
    {
        state = "unknown";
    }
    json!({
        "alias": served_alias(&account["alias"]).filter(|alias| !alias.is_empty()).unwrap_or_else(|| "account".to_string()),
        "label": plan_label(&account["label"]), "plan": plan(&account["plan"]),
        "active_default": account["active"] == true, "state": state, "error_code": code,
        "last_good_observed_at": int_ms(&account["last_good_observed_at"]), "windows": windows,
    })
}

/// The fields of a kept object, for a test that looks at what is kept.
pub fn kept_fields(seats: &Seats) -> Map<String, Value> {
    serde_json::to_value(seats)
        .ok()
        .and_then(|kept| kept.as_object().cloned())
        .unwrap_or_default()
}
