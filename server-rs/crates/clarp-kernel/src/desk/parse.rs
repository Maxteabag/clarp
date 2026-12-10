use super::*;

// ---- numbers, as the tool says them --------------------------------------------------------

/// A number that is one: no yes or no, and not without end.
pub(super) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(said) => said.as_f64().filter(|said| said.is_finite()),
        _ => None,
    }
}

/// A number to so many places, as Python's `round` gives it.
pub(super) fn places(said: f64, count: usize) -> f64 {
    format!("{said:.count$}").parse().unwrap_or(said)
}

/// A used part of the whole, 0 to 1, to four places; nothing for what is no number, is below
/// nothing or far above the whole (`_ratio`). A missing number is never 0.
pub(super) fn ratio(value: &Value) -> Option<f64> {
    let said = number(value).filter(|said| (0.0..=1.5).contains(said))?;
    Some(places(said.min(1.0), 4))
}

/// What is left of a whole of which so much is used.
pub(super) fn left(used: Option<f64>) -> Value {
    used.map_or(Value::Null, |used| json!(places(1.0 - used, 4)))
}

/// Seconds since 1970 as milliseconds; nothing for a moment that is none
/// (`_epoch_ms_from_seconds`).
pub(super) fn ms_of_seconds(value: &Value) -> Option<i64> {
    let said = number(value).filter(|said| *said > 0.0)?;
    Some((said * 1000.0).round_ties_even() as i64)
}

/// A moment in milliseconds; nothing for one that is none (`_int_ms`).
pub(super) fn moment(value: &Value) -> Option<i64> {
    let whole = number(value)?.round_ties_even() as i64;
    (whole > 0).then_some(whole)
}

/// A count, as Python's `int(value or 0)` makes one of a number.
pub(super) fn count(value: &Value) -> i64 {
    match value {
        Value::Bool(yes) => i64::from(*yes),
        other => number(other).map_or(0, |said| said.trunc() as i64),
    }
}

/// A whole number that is written as one (a yes counts as 1, as it does in Python).
pub(super) fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(yes) => Some(i64::from(*yes)),
        Value::Number(said) => said.as_i64(),
        _ => None,
    }
}

/// The first of these that says something, as a text (`str(a or b or "")`).
pub(super) fn said(values: &[&Value]) -> String {
    match values.iter().find(|value| python::truthy(value)) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => python::repr(other),
        None => String::new(),
    }
}

pub(super) fn text_of(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

pub(super) fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

// ---- what kind of window a label is ----------------------------------------------------------

fn pair(kind: &str, short: &str) -> Option<(String, String)> {
    Some((kind.to_string(), short.to_string()))
}

/// Claude: "All models · 5-hour" and "All models · weekly" are the account's own windows;
/// "<Model> · weekly" is that model's (`_claude_window_meta`).
fn claude_window(raw: &str) -> Option<(String, String)> {
    let lower = raw.to_lowercase();
    let five_hours = lower.contains("5-hour") || lower.contains("5h");
    let every_model = lower.starts_with("all models");
    if (every_model || !raw.contains('·')) && five_hours {
        return pair("5h", "5h");
    }
    if every_model && lower.contains("weekly") {
        return pair("7d", "Weekly");
    }
    let (family, title) = FAMILIES.iter().find(|(family, _)| lower.contains(family))?;
    if five_hours {
        pair(&format!("model:{family}:5h"), &format!("{title} 5h"))
    } else {
        pair(&format!("model:{family}"), title)
    }
}

/// Codex: the tool labels a window "<limit> [tier] <span>"; the account's own limit carries
/// the tool's name (`_codex_window_meta`).
fn codex_window(tool: &str, raw: &str) -> Option<(String, String)> {
    let lower = raw.to_lowercase();
    let five_hours = lower.contains("5-hour") || lower.contains("5h");
    if lower.contains("spark") {
        return if five_hours {
            pair("model:spark:5h", "Spark 5h")
        } else {
            pair("model:spark", "Spark wk")
        };
    }
    let spaced = lower.replace('·', " ");
    let words: Vec<&str> = spaced.split_whitespace().collect();
    if words.first() != Some(&tool) && words.len() != 1 {
        return None;
    }
    if five_hours {
        pair("5h", "5h")
    } else if lower.contains("30-day") {
        pair("30d", "30-day")
    } else if lower.contains("weekly") {
        pair("7d", "Weekly")
    } else {
        None
    }
}

/// The kind of a window and its short name, from the label the tool gives it
/// (`_window_meta`). A window of the account itself gets one of three kinds; a window of one
/// model never does, and the kind is what keeps the two apart. A label of a tool that has no
/// reading here, and one that is none of a tool's own, is a window by its own name.
pub fn window_kind(tool: &str, label: &str) -> (String, String) {
    let raw = python::strip(label);
    let known = match tool {
        "claude" => claude_window(raw),
        "codex" => codex_window(tool, raw),
        _ => None,
    };
    known.unwrap_or_else(|| {
        let short = python::first(raw, 24);
        let lower = raw.to_lowercase();
        (
            format!("window:{}", python::first(&lower, 24)),
            if short.is_empty() { "Window" } else { short }.to_string(),
        )
    })
}

/// The command a person types in a terminal to take a session of a tool up again, for an app
/// to show or copy; none for a tool that has none this Host knows of: nobody is offered
/// another tool's (`_resume_command`).
pub fn resume_command(tool: &str, session: &str) -> Option<String> {
    match python::strip(tool).to_lowercase().as_str() {
        "claude" => Some(format!("claude --resume {session}")),
        "codex" => Some(format!("codex resume {session}")),
        _ => None,
    }
}

// ---- what the list adds to an account --------------------------------------------------------

/// What the list adds to an account when it says nothing of it (`no_extras`).
pub(super) fn nothing_added() -> Map<String, Value> {
    let nothing = json!({
        "email": "", "workspace": "", "plan": "", "plan_code": null, "rate_limit_tier": "",
        "error_code": null, "blocked": false, "extra_usage": false, "blocked_models": [],
        "access_expires_at": null, "access_hours_left": null, "refresh_expires_at": null,
        "signin_days_left": null, "signin_due_soon": null, "token_expires_at": null,
        "token_hours_left": null, "api_key_present": null, "extra_usage_enabled": null,
        "extra_usage_reason": "",
    });
    nothing.as_object().cloned().unwrap_or_default()
}

pub(super) fn rounded(value: &Value, count: usize) -> Value {
    number(value).map_or(Value::Null, |said| json!(places(said, count)))
}

/// A row of an account of Claude (`_claude_extras`).
pub(super) fn claude_adds(row: &Value) -> Value {
    let usage = &row["usage"];
    let usage = if usage.is_object() {
        usage
    } else {
        &Value::Null
    };
    let models: Vec<&Value> = items(&usage["blocked_models"])
        .iter()
        .filter(|model| {
            model
                .as_str()
                .is_some_and(|model| !python::strip(model).is_empty())
        })
        .collect();
    let enabled = usage.get("extra_usage_enabled");
    json!({
        "email": row["email"], "workspace": row["org"], "plan": row["plan_label"],
        "plan_code": row["plan"], "rate_limit_tier": row["rate_limit_tier"],
        "error_code": row["error_code"].as_str(),
        "extra_usage": usage["extra_usage_enabled"] == true,
        "blocked_models": models,
        "access_expires_at": moment(&row["access_expires_at"]),
        "access_hours_left": rounded(&row["access_hours_left"], 2),
        "refresh_expires_at": moment(&row["refresh_expires_at"]),
        "signin_days_left": rounded(&row["signin_days_left"], 1),
        "signin_due_soon": python::truthy(&row["signin_due_soon"]),
        "extra_usage_enabled": enabled.map(python::truthy),
        "extra_usage_reason": said(&[&usage["extra_usage_reason"]]),
    })
}

/// A row of an account of Codex (`_codex_extras`).
pub(super) fn codex_adds(row: &Value) -> Value {
    let usage = &row["usage"];
    json!({
        "email": row["email"], "workspace": row["account_id"], "plan": row["plan"],
        "plan_code": row["plan"],
        "blocked": usage.is_object() && python::truthy(&usage["blocked"]),
        "token_expires_at": ms_of_seconds(&row["token_expires_at"]),
        "token_hours_left": rounded(&row["token_hours_left"], 2),
        "api_key_present": row.get("api_key_present").map(python::truthy),
    })
}

/// The rows of the list by the alias each is of; of two of one alias, the later.
pub(super) fn by_alias(rows: &Value) -> Map<String, Value> {
    let mut found = Map::new();
    for row in items(rows) {
        if let (true, Some(alias)) = (row.is_object(), row["alias"].as_str()) {
            found.insert(alias.to_string(), row.clone());
        }
    }
    found
}
