//! Pure artifact list projection, truncation, plan slimming, and streaming payload serializers.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::model::{
    LIST_GOAL_BULKY_TEXT_BYTES, LIST_GOAL_OUTCOME_MAX_CHARS, LIST_GOAL_REASON_MAX_CHARS,
    LIST_INLINE_CONTENT_LIMIT, LIST_ITEM_DETAIL_MAX_CHARS, LIST_ITEM_TITLE_MAX_CHARS,
    LIST_PLAN_HISTORY_LIMIT,
};

/// Truncates UTF-8 text to at most `max_bytes` on a character boundary, appending a list-view
/// truncation marker when clipped.
pub fn truncate_list_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 32);
    out.push_str(&text[..end]);
    out.push_str("\n… (truncated in list view)");
    out
}

/// Clips text to at most `max_chars` Unicode scalar values with a trailing ellipsis, returning
/// `None` when the text already fits.
pub fn clip_chars(text: &str, max_chars: usize) -> Option<String> {
    if text.chars().count() <= max_chars {
        return None;
    }
    let clipped: String = text.chars().take(max_chars).collect();
    Some(format!("{clipped}…"))
}

/// Slims nested plan items for compact artifact list views while preserving client-required fields.
pub fn slim_plan_items(items: &mut [Value], has_goal: bool) {
    for item in items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        obj.remove("plan_id");
        if obj
            .get("required")
            .is_some_and(|v| v == &Value::Bool(true) || v.as_i64() == Some(1))
        {
            obj.remove("required");
        }
        if obj.get("parent_id").is_some_and(Value::is_null) {
            obj.remove("parent_id");
        }
        if obj
            .get("paused")
            .is_some_and(|v| v.is_null() || v == &Value::Bool(false))
        {
            obj.remove("paused");
        }
        if let Some(title) = obj.get("title").and_then(Value::as_str)
            && let Some(clipped) = clip_chars(title, LIST_ITEM_TITLE_MAX_CHARS)
        {
            obj.insert("title".to_owned(), Value::String(clipped));
        }
        if has_goal {
            // Keep `detail: ""` (required String in clients).
            obj.insert("detail".to_owned(), Value::String(String::new()));
            obj.remove("started_at");
            obj.remove("completed_at");
        } else {
            if let Some(detail) = obj.get("detail").and_then(Value::as_str)
                && let Some(clipped) = clip_chars(detail, LIST_ITEM_DETAIL_MAX_CHARS)
            {
                obj.insert("detail".to_owned(), Value::String(clipped));
            }
            if obj.get("started_at").is_some_and(Value::is_null) {
                obj.remove("started_at");
            }
            if obj.get("completed_at").is_some_and(Value::is_null) {
                obj.remove("completed_at");
            }
        }
        if let Some(subtasks) = obj.get_mut("subtasks").and_then(Value::as_array_mut) {
            slim_plan_items(subtasks, has_goal);
        }
    }
}

/// Strips heavy plan/goal subfields from list-projected plan rows.
pub fn slim_plan_extras(plan: &mut Value) {
    let Some(obj) = plan.as_object_mut() else {
        return;
    };
    let has_goal = obj.get("goal").is_some_and(Value::is_object);
    for key in [
        "history",
        "subgoals",
        "ledger",
        "updater",
        "counts",
        "agent_id",
        "session",
        "recovery_enabled",
        "completion_verified",
    ] {
        obj.remove(key);
    }
    if obj.get("completed_at").is_some_and(Value::is_null) {
        obj.remove("completed_at");
    }
    if obj.get("legacy") == Some(&Value::Bool(false)) {
        obj.remove("legacy");
    }
    if let Some(items) = obj.get_mut("items").and_then(Value::as_array_mut) {
        slim_plan_items(items, has_goal);
    }
    if let Some(goal) = obj.get_mut("goal").and_then(Value::as_object_mut) {
        for key in [
            "documents",
            "updater",
            "checkpoint",
            "native_session_id",
            "owner_agent_id",
            "recovery_limit",
            "history_offset",
        ] {
            goal.remove(key);
        }
        if let Some(outcome) = goal.get("outcome").and_then(Value::as_str)
            && let Some(clipped) = clip_chars(outcome, LIST_GOAL_OUTCOME_MAX_CHARS)
        {
            goal.insert("outcome".to_owned(), Value::String(clipped));
        }
        if goal.contains_key("limits") {
            goal.insert("limits".to_owned(), Value::String(String::new()));
        }
        if goal.contains_key("criteria") {
            goal.insert("criteria".to_owned(), Value::Array(Vec::new()));
        }
        if let Some(continuation) = goal.get("continuation").and_then(Value::as_object) {
            let state = continuation
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("idle")
                .to_owned();
            let reason = if matches!(
                state.as_str(),
                "blocked" | "attention" | "waiting" | "retry"
            ) {
                let raw = continuation
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                clip_chars(raw, LIST_GOAL_REASON_MAX_CHARS).unwrap_or_else(|| raw.to_owned())
            } else {
                String::new()
            };
            let mut slim_cont = Map::with_capacity(3);
            slim_cont.insert("state".to_owned(), Value::String(state));
            slim_cont.insert("reason".to_owned(), Value::String(reason));
            if let Some(due_at) = continuation.get("due_at").filter(|v| !v.is_null()) {
                slim_cont.insert("due_at".to_owned(), due_at.clone());
            }
            goal.insert("continuation".to_owned(), Value::Object(slim_cont));
        }
    }
}

/// Returns whether a plan JSON object is bulky enough to warrant slimming in default list views.
pub fn plan_is_bulky(plan: &Value) -> bool {
    let goal = plan.get("goal").and_then(Value::as_object);
    let goal_bulky = goal.is_some_and(|g| {
        g.get("history_omitted").is_some_and(Value::is_object)
            || g.get("history")
                .and_then(Value::as_array)
                .is_some_and(|h| h.len() > LIST_PLAN_HISTORY_LIMIT)
            || g.get("checkpoint").is_some_and(Value::is_object)
            || g.get("updater").is_some_and(Value::is_object)
            || g.get("documents")
                .and_then(Value::as_array)
                .is_some_and(|d| !d.is_empty())
            || g.get("outcome")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() > LIST_GOAL_BULKY_TEXT_BYTES)
            || g.get("limits")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() > LIST_GOAL_BULKY_TEXT_BYTES)
            || g.get("criteria")
                .and_then(Value::as_array)
                .is_some_and(|criteria| {
                    criteria.iter().any(|c| {
                        c.get("evidence")
                            .and_then(Value::as_str)
                            .is_some_and(|e| !e.is_empty())
                            || c.get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.len() > LIST_ITEM_DETAIL_MAX_CHARS)
                    })
                })
    });
    let plan_history_big = plan
        .get("history")
        .and_then(Value::as_array)
        .is_some_and(|h| h.len() > LIST_PLAN_HISTORY_LIMIT);
    let has_accounting = plan
        .get("ledger")
        .and_then(|l| l.get("accounting"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_subgoals = plan
        .get("subgoals")
        .and_then(Value::as_array)
        .is_some_and(|s| !s.is_empty());
    let has_items = plan
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    goal_bulky || plan_history_big || has_accounting || has_subgoals || has_items
}

/// Zero-copy serializer that injects or replaces `"content"` in a payload map.
pub struct PayloadWithContent<'a> {
    pub payload: &'a Map<String, Value>,
    pub content: &'a str,
}

impl Serialize for PayloadWithContent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let has_content = self.payload.contains_key("content");
        let len = self.payload.len() + usize::from(!has_content);
        let mut map = serializer.serialize_map(Some(len))?;
        for (key, value) in self.payload {
            if key == "content" {
                map.serialize_entry("content", self.content)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        if !has_content {
            map.serialize_entry("content", self.content)?;
        }
        map.end()
    }
}

/// Zero-copy serializer that slims `payload` for list views by omitting bulky content/diff duplicates.
pub struct SlimPayload<'a> {
    pub payload: &'a Map<String, Value>,
    pub page_content: Option<&'a str>,
    pub omit_content: bool,
    pub omit_large_duplicates: bool,
}

impl Serialize for SlimPayload<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        let mut wrote_content = false;
        for (key, value) in self.payload {
            if key == "content" {
                if self.omit_content {
                    continue;
                }
                if let Some(content) = self.page_content {
                    map.serialize_entry("content", content)?;
                    wrote_content = true;
                    continue;
                }
                if self.omit_large_duplicates
                    && value
                        .as_str()
                        .is_some_and(|text| text.len() > LIST_INLINE_CONTENT_LIMIT)
                {
                    continue;
                }
                map.serialize_entry(key, value)?;
                wrote_content = true;
            } else if key == "diff"
                && self.omit_large_duplicates
                && value
                    .as_str()
                    .is_some_and(|text| text.len() > LIST_INLINE_CONTENT_LIMIT)
            {
                continue;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        if !self.omit_content
            && !wrote_content
            && let Some(content) = self.page_content
        {
            map.serialize_entry("content", content)?;
        }
        map.end()
    }
}

/// Metadata object emitted under `"content_omitted"` when a bulky HTML page is left out of a list.
#[derive(Serialize)]
pub struct ContentOmitted<'a> {
    pub reason: &'static str,
    pub bytes: u64,
    pub sha256: String,
    pub version: Option<&'a Value>,
    pub updated_at: i64,
}

/// Decodes `%XX` sequences in a URL path segment (lossy UTF-8 for invalid sequences).
pub fn percent_decode_path(part: &str) -> String {
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|two| std::str::from_utf8(two).ok())
            .and_then(|two| u8::from_str_radix(two, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a `?full=` query parameter (`"1"` or case-insensitive `"true"`).
pub fn parse_full_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        let trimmed = value.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}
