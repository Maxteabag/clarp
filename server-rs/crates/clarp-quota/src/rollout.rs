//! Pure rollout timestamp ordering, JSON line extraction, and credential marker parsers.

use serde_json::Value;

/// Computes the effective completion timestamp for a turn: clamped to `now_ms`, and strictly
/// after any rate-limit observation written during that turn.
pub fn completed_at(ended_ms: i64, its_word_ms: Option<i64>, now_ms: i64) -> i64 {
    let at_ms = ended_ms.min(now_ms);
    its_word_ms.map_or(at_ms, |said| at_ms.max(said + 1))
}

/// Decides whether a rollout limit observation written at `written_ms` should be accepted
/// for a login active since `login_since_ms` given an already-kept timestamp `kept_ms`.
pub fn taken(
    written_ms: i64,
    login_since_ms: i64,
    kept_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    let at_ms = written_ms.min(now_ms);
    let of_this_login = written_ms >= login_since_ms;
    let newer = kept_ms.is_none_or(|kept| at_ms > kept);
    (of_this_login && newer).then_some(at_ms)
}

/// Parses a single Codex rollout JSONL line for a `token_count` `rate_limits` payload and
/// its parsed timestamp.
pub fn parse_rollout_record(
    line: &str,
    parse_time: impl Fn(&str) -> Option<i64>,
) -> Option<(Value, i64)> {
    if !line.contains("\"rate_limits\"") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let payload = &row["payload"];
    if row["type"] != "event_msg" || payload["type"] != "token_count" {
        return None;
    }
    let record = payload.get("rate_limits").filter(|said| said.is_object())?;
    let written_ms = parse_time(row["timestamp"].as_str()?)?;
    Some((record.clone(), written_ms))
}

/// Extracts `(access_token, account_id)` from a Codex `auth.json` blob when `auth_mode == "chatgpt"`.
pub fn extract_chatgpt_tokens(login_file: &[u8]) -> Option<(String, String)> {
    let read: Value = serde_json::from_slice(login_file).ok()?;
    if read["auth_mode"] != "chatgpt" {
        return None;
    }
    let said = |name: &str| {
        let text = read["tokens"][name].as_str().unwrap_or("").trim();
        (!text.is_empty()).then(|| text.to_string())
    };
    Some((said("access_token")?, said("account_id")?))
}

/// Builds a stable Claude account marker from an `oauthAccount` or `claudeAiOauth` JSON object
/// (accountUuid, organizationUuid, lowercased emailAddress). Returns `None` if all fields are empty.
pub fn claude_oauth_marker(said: &Value, by: &str) -> Option<String> {
    let part = |name: &str| said[name].as_str().unwrap_or("").trim().to_string();
    let (account, organization) = (part("accountUuid"), part("organizationUuid"));
    let address = part("emailAddress").to_lowercase();
    let any = !(account.is_empty() && organization.is_empty() && address.is_empty());
    any.then(|| format!("{by}:{account}\0{organization}\0{address}"))
}
