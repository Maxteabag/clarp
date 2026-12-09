//! Streaming wire serialization, list slimming, and TTL estimation for library rows.

use super::*;

pub(super) const LIBRARY_CACHE_MAX: usize = 8;
pub(super) const LIBRARY_CACHE_MAX_BYTES: usize = 12 << 20;
pub(super) const LIBRARY_CACHE_TOTAL_MAX_BYTES: usize = 12 << 20;
pub(super) const SCOPED_LIBRARY_CACHE_MAX: usize = 4;
pub(super) const SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(super) const LIBRARY_TTL_QUIET_MS: i64 = 60_000;
pub(super) const LIBRARY_TTL_ACTIVE_MS: i64 = 5_000;

pub(super) const RETIRED_ARTIFACT_TYPES: [&str; 4] = ["image", "image_gallery", "live_task", "event"];
pub(super) const SAFE_INTEGER: i64 = 9_007_199_254_740_991;
pub(super) const INTEGER_FIELDS: [&str; 9] = [
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "files_changed",
    "additions",
    "deletions",
    "total_steps",
    "completed_steps",
];
pub(super) const PUBLIC_FIELDS: [&str; 51] = [
    "target_at",
    "url",
    "thumbnail_url",
    "mime_type",
    "file_name",
    "content",
    "source_url",
    "commit",
    "branch",
    "repository",
    "progress",
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "sources",
    "columns",
    "rows",
    "chart",
    "recipients",
    "subject",
    "starts_at",
    "ends_at",
    "time_zone",
    "location",
    "notes",
    "all_day",
    "version",
    "build",
    "environment",
    "files_changed",
    "additions",
    "deletions",
    "diff",
    "path_label",
    "artifact_ids",
    "asset_id",
    "asset_ids",
    "root",
    "relative_path",
    "provider",
    "run_id",
    "run_url",
    "workflow_name",
    "current_step",
    "conclusion",
    "total_steps",
    "completed_steps",
    "read_only",
    "connect_origins",
    "metadata",
];

pub(super) fn artifact_is_listed(artifact: &Artifact) -> bool {
    artifact.deleted_at.is_none() && !RETIRED_ARTIFACT_TYPES.contains(&artifact.kind.as_str())
}

pub(super) fn scalar_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => match number.as_i64() {
            Some(whole) => whole.abs() <= SAFE_INTEGER,
            None => number.as_f64().is_some_and(f64::is_finite) && !number.is_u64(),
        },
        _ => false,
    }
}

pub(super) fn chart_is_typed(chart: &Value) -> bool {
    chart.is_object()
        && matches!(
            chart.get("kind").and_then(Value::as_str),
            Some("bar" | "line")
        )
        && ["category_column", "value_column"]
            .iter()
            .all(|field| chart.get(field).is_none_or(Value::is_string))
}

pub(super) fn shown_as_it_is(key: &str, value: &Value) -> bool {
    let strings = |value: &Value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    };
    match key {
        "progress" => value
            .as_f64()
            .is_some_and(|progress| value.is_number() && (0.0..=1.0).contains(&progress)),
        "all_day" | "read_only" => value.is_boolean(),
        "connect_origins" => reports::connect_origins(value).is_ok(),
        "columns" | "recipients" | "artifact_ids" | "asset_ids" => strings(value),
        "rows" => value.as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row.as_array()
                    .is_some_and(|cells| cells.iter().all(scalar_value))
            })
        }),
        "sources" => value.as_array().is_some_and(|sources| {
            sources.iter().all(|source| {
                source.is_object()
                    && source.get("title").is_some_and(Value::is_string)
                    && source.get("url").is_some_and(Value::is_string)
            })
        }),
        "chart" => chart_is_typed(value),
        "metadata" => value.is_object(),
        key if INTEGER_FIELDS.contains(&key) => value.is_i64() || value.is_u64(),
        _ => value.is_string(),
    }
}

pub(super) struct PayloadWithContent<'a> {
    payload: &'a Map<String, Value>,
    content: &'a str,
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

/// Threshold above which list responses omit bulky HTML form pages (emitting `content_omitted`)
/// and strip redundant `payload.content` / `payload.diff` duplicates.
pub(super) const LIST_INLINE_CONTENT_LIMIT: usize = 4_096;
/// Threshold above which list responses cap non-`html_form` inline `content`/`diff` blobs.
pub(super) const LIST_MAX_INLINE_TEXT_BYTES: usize = 16_384;
/// Plan history count above which default list responses omit history via `history_omitted`.
pub(super) const LIST_PLAN_HISTORY_LIMIT: usize = 5;
/// Maximum step title characters kept in slimmed plan list rows.
pub(super) const LIST_ITEM_TITLE_MAX_CHARS: usize = 120;
/// Maximum item detail characters kept in slimmed non-goal plan list rows.
pub(super) const LIST_ITEM_DETAIL_MAX_CHARS: usize = 160;
/// Maximum goal outcome characters kept in slimmed plan list rows.
pub(super) const LIST_GOAL_OUTCOME_MAX_CHARS: usize = 120;
/// Maximum continuation reason characters kept for attention/blocked/waiting goals in list rows.
pub(super) const LIST_GOAL_REASON_MAX_CHARS: usize = 120;
/// Maximum unslimmed goal text length before a plan is treated as bulky on default lists.
pub(super) const LIST_GOAL_BULKY_TEXT_BYTES: usize = 200;

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let finalized = Sha256::digest(bytes);
    let mut out = String::with_capacity(finalized.len() * 2);
    for byte in finalized {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn truncate_list_text(text: &str, max_bytes: usize) -> String {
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

pub(super) fn clip_chars(text: &str, max_chars: usize) -> Option<String> {
    if text.chars().count() <= max_chars {
        return None;
    }
    let clipped: String = text.chars().take(max_chars).collect();
    Some(format!("{clipped}…"))
}

pub(super) fn slim_plan_items(items: &mut [Value], has_goal: bool) {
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
            // Durable goal plans carry `history_omitted`, so clients hydrate full detail on open.
            // Keep `detail: ""` (required String in iOS `AgentTaskItem`).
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

pub(super) fn slim_plan_extras(plan: &mut Value) {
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

pub(super) fn plan_is_bulky(plan: &Value) -> bool {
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

pub(super) struct SlimPayload<'a> {
    payload: &'a Map<String, Value>,
    page_content: Option<&'a str>,
    omit_content: bool,
    omit_large_duplicates: bool,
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

#[derive(Serialize)]
pub(super) struct ContentOmitted<'a> {
    reason: &'static str,
    bytes: u64,
    sha256: String,
    version: Option<&'a Value>,
    updated_at: i64,
}

/// Directly serializes an `Artifact` into JSON wire format by borrowing its fields, payload
/// values, and cached report HTML without allocating an intermediate `serde_json::Value` DOM.
pub(super) struct WireArtifactRow<'a> {
    pub(super) artifact: &'a Artifact,
    pub(super) persona: &'a str,
    pub(super) goals: &'a GoalBook,
    pub(super) now_ms: i64,
    pub(super) representation: &'a str,
    pub(super) full: bool,
    pub(super) capable: render_spec::Access,
    pub(super) page_content: Option<&'a str>,
    pub(super) attention_bucket: Option<&'static str>,
    pub(super) hydrated_plan: Option<&'a Value>,
}

impl Serialize for WireArtifactRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.artifact.kind == spec::KIND {
            let mut row = self.artifact.public(self.persona, self.goals, self.now_ms);
            if self.capable.allows(self.artifact) {
                spec::marked(&mut row, self.artifact);
            }
            if let Some(bucket) = self.attention_bucket
                && let Some(fields) = row.as_object_mut()
            {
                fields.insert(
                    "attention_bucket".to_owned(),
                    Value::String(bucket.to_owned()),
                );
            }
            return row.serialize(serializer);
        }
        let is_html_form = self.artifact.kind == "html_form";
        let omit_page = self.artifact.page.as_ref().is_some_and(|page| {
            self.representation == "summary-v1"
                || (!self.full && page.bytes > LIST_INLINE_CONTENT_LIMIT as u64)
        });
        let inline_html_content = (is_html_form && self.artifact.page.is_none())
            .then(|| self.artifact.payload.get("content").and_then(Value::as_str))
            .flatten();
        let omit_inline_html = inline_html_content.is_some_and(|html| {
            self.representation == "summary-v1"
                || (!self.full && html.len() > LIST_INLINE_CONTENT_LIMIT)
        });
        let omit_html_content = omit_page || omit_inline_html;
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("artifact_id", &self.artifact.artifact_id)?;
        map.serialize_entry("agent_id", &self.artifact.agent_id)?;
        map.serialize_entry("session", &self.artifact.session)?;
        map.serialize_entry("type", &self.artifact.kind)?;
        map.serialize_entry("title", &self.artifact.title)?;
        map.serialize_entry("summary", &self.artifact.summary)?;
        map.serialize_entry("status", &self.artifact.status)?;
        map.serialize_entry("reference_id", &self.artifact.reference_id)?;
        map.serialize_entry("payload_version", &1_u8)?;
        map.serialize_entry("source_message_id", "")?;
        map.serialize_entry("source_trace_id", &self.artifact.source_trace_id)?;
        map.serialize_entry("created_at", &self.artifact.created_at)?;
        map.serialize_entry("updated_at", &self.artifact.updated_at)?;
        map.serialize_entry("completed_at", &self.artifact.completed_at)?;
        map.serialize_entry("deleted_at", &self.artifact.deleted_at)?;
        map.serialize_entry("archived_at", &self.artifact.archived_at)?;
        map.serialize_entry("pinned_at", &self.artifact.pinned_at)?;
        map.serialize_entry("agent_name", self.persona)?;
        map.serialize_entry("pinned", &self.artifact.pinned_at.is_some())?;
        if self.representation.is_empty() {
            if !self.full {
                map.serialize_entry(
                    "payload",
                    &SlimPayload {
                        payload: &self.artifact.payload,
                        page_content: (!omit_page).then_some(self.page_content).flatten(),
                        omit_content: omit_html_content,
                        omit_large_duplicates: true,
                    },
                )?;
            } else if let Some(content) = self.page_content {
                map.serialize_entry(
                    "payload",
                    &PayloadWithContent {
                        payload: &self.artifact.payload,
                        content,
                    },
                )?;
            } else {
                map.serialize_entry("payload", &self.artifact.payload)?;
            }
        }
        let mut version_for_omitted: Option<&Value> = None;
        if !self.artifact.payload.is_empty() {
            for &key in &PUBLIC_FIELDS {
                if let Some(value) = self
                    .artifact
                    .payload
                    .get(key)
                    .filter(|value| shown_as_it_is(key, value))
                {
                    if key == "version" {
                        version_for_omitted = Some(value);
                    }
                    if key == "content" {
                        if self.artifact.page.is_some() || omit_inline_html {
                            continue;
                        }
                        if !self.full
                            && !is_html_form
                            && let Some(text) = value.as_str()
                            && text.len() > LIST_MAX_INLINE_TEXT_BYTES
                        {
                            let clipped = truncate_list_text(text, LIST_MAX_INLINE_TEXT_BYTES);
                            map.serialize_entry(key, &clipped)?;
                            continue;
                        }
                    }
                    if key == "diff"
                        && !self.full
                        && let Some(text) = value.as_str()
                        && text.len() > LIST_MAX_INLINE_TEXT_BYTES
                    {
                        let clipped = truncate_list_text(text, LIST_MAX_INLINE_TEXT_BYTES);
                        map.serialize_entry(key, &clipped)?;
                        continue;
                    }
                    map.serialize_entry(key, value)?;
                }
            }
        }
        match self.artifact.kind.as_str() {
            "decision" | "question" => {
                let decision = self
                    .artifact
                    .decision
                    .as_ref()
                    .map(|decision| decision.public(self.artifact));
                map.serialize_entry("decision", &decision)?;
            }
            "plan" if !self.artifact.reference_id.is_empty() => {
                let mut plan = self
                    .hydrated_plan
                    .cloned()
                    .or_else(|| self.goals.get(&self.artifact.reference_id, self.now_ms));
                let dehydrated = self.hydrated_plan.is_none()
                    && self
                        .goals
                        .plan(&self.artifact.reference_id)
                        .is_some_and(|p| p.dehydrated);
                if let Some(ref mut plan_val) = plan
                    && (self.representation == "summary-v1"
                        || (!self.full && (dehydrated || plan_is_bulky(plan_val))))
                {
                    omit_plan_history(plan_val);
                    slim_plan_extras(plan_val);
                }
                map.serialize_entry("plan", &plan)?;
            }
            _ => {}
        }
        if let Some(bucket) = self.attention_bucket {
            map.serialize_entry("attention_bucket", bucket)?;
        }
        if let Some(page) = &self.artifact.page {
            if omit_page {
                map.serialize_entry(
                    "content_omitted",
                    &ContentOmitted {
                        reason: "summary",
                        bytes: page.bytes,
                        sha256: format!("c1:{}", page.sha256),
                        version: version_for_omitted,
                        updated_at: self.artifact.updated_at,
                    },
                )?;
            } else {
                map.serialize_entry("content", self.page_content.unwrap_or(""))?;
            }
        } else if omit_inline_html && let Some(html) = inline_html_content {
            map.serialize_entry(
                "content_omitted",
                &ContentOmitted {
                    reason: "summary",
                    bytes: html.len() as u64,
                    sha256: format!("c1:{}", sha256_hex(html.as_bytes())),
                    version: version_for_omitted,
                    updated_at: self.artifact.updated_at,
                },
            )?;
        }
        map.end()
    }
}

pub(super) struct PreparedArtifact {
    pub(super) member: Arc<Member>,
    pub(super) view: Arc<View>,
    pub(super) artifact_id: String,
    pub(super) page_content: Option<Arc<String>>,
    pub(super) attention_bucket: Option<&'static str>,
    pub(super) hydrated_plan: Option<Value>,
}

impl PreparedArtifact {
    pub(super) fn artifact(&self) -> Option<&Artifact> {
        self.view.books.artifacts.any(&self.artifact_id)
    }
}

pub(super) struct WireArtifactSlice<'a> {
    pub(super) items: &'a [PreparedArtifact],
    pub(super) now_ms: i64,
    pub(super) representation: &'a str,
    pub(super) full: bool,
    pub(super) capable: render_spec::Access,
}

impl Serialize for WireArtifactSlice<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for item in self.items {
            if let Some(artifact) = item.artifact() {
                seq.serialize_element(&WireArtifactRow {
                    artifact,
                    persona: &item.member.record.persona,
                    goals: &item.view.books.goals,
                    now_ms: self.now_ms,
                    representation: self.representation,
                    full: self.full,
                    capable: self.capable,
                    page_content: item.page_content.as_deref().map(String::as_str),
                    attention_bucket: item.attention_bucket,
                    hydrated_plan: item.hydrated_plan.as_ref(),
                })?;
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
pub(super) struct WireArtifactsEnvelope<'a> {
    pub(super) artifacts: WireArtifactSlice<'a>,
}

#[derive(Serialize)]
pub(super) struct WireInboxEnvelope<'a> {
    pub(super) artifacts: WireArtifactSlice<'a>,
    pub(super) next_cursor: Option<&'a str>,
    pub(super) snapshot_revision: &'a str,
    pub(super) total: usize,
    pub(super) index_version: u64,
}

pub(super) fn estimate_selected_json_bytes(items: &[PreparedArtifact], representation: &str) -> usize {
    let dup = if representation.is_empty() { 2 } else { 1 };
    let mut bytes = items.len().saturating_mul(1024).max(4096);
    for item in items {
        if let Some(artifact) = item.artifact() {
            bytes = bytes
                .saturating_add(artifact.title.len())
                .saturating_add(artifact.summary.len());
            if let Some(content) = artifact.payload.get("content").and_then(Value::as_str) {
                bytes = bytes.saturating_add(content.len().saturating_mul(dup));
            }
            if let Some(diff) = artifact.payload.get("diff").and_then(Value::as_str) {
                bytes = bytes.saturating_add(diff.len().saturating_mul(dup));
            }
        }
        if let Some(page) = &item.page_content {
            bytes = bytes.saturating_add(page.len().saturating_mul(dup));
        }
    }
    bytes.min(12 << 20)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LibraryTtl {
    /// How long the serialized body may be served verbatim without refreshing ticking plan clocks.
    pub(super) body_ms: i64,
    /// How long the clock-insensitive ETag stays valid before any decision deadline can fire.
    pub(super) etag_ms: i64,
}

pub(super) fn library_ttl_for_selected(items: &[PreparedArtifact], now_ms: i64) -> LibraryTtl {
    let mut etag_ms = LIBRARY_TTL_QUIET_MS;
    let mut has_active_plan = false;
    for item in items {
        let Some(artifact) = item.artifact() else {
            continue;
        };
        if let Some(exp) = artifact.decision.as_ref().and_then(|d| d.expires_at)
            && exp > now_ms
        {
            etag_ms = etag_ms.min(exp.saturating_sub(now_ms));
        }
        if artifact.kind == "plan"
            && !artifact.reference_id.is_empty()
            && item
                .view
                .books
                .goals
                .plan(&artifact.reference_id)
                .is_some_and(|plan| matches!(plan.status.as_str(), "in_progress" | "active"))
        {
            has_active_plan = true;
        }
    }
    let body_ms = if has_active_plan {
        etag_ms.min(LIBRARY_TTL_ACTIVE_MS)
    } else {
        etag_ms
    };
    LibraryTtl { body_ms, etag_ms }
}

