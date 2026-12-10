//! Streaming wire serialization, list slimming, and TTL estimation for library rows.

use super::*;

pub(super) const LIBRARY_CACHE_MAX: usize = 8;
pub(super) const LIBRARY_CACHE_MAX_BYTES: usize = 12 << 20;
pub(super) const LIBRARY_CACHE_TOTAL_MAX_BYTES: usize = 12 << 20;
pub(super) const SCOPED_LIBRARY_CACHE_MAX: usize = 4;
pub(super) const SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(super) const LIBRARY_TTL_QUIET_MS: i64 = 60_000;
pub(super) const LIBRARY_TTL_ACTIVE_MS: i64 = 5_000;

pub(super) use clarp_artifacts::model::{
    LIST_INLINE_CONTENT_LIMIT, LIST_MAX_INLINE_TEXT_BYTES, PUBLIC_FIELDS, shown_as_it_is,
};
pub(super) use clarp_artifacts::projection::{
    ContentOmitted, PayloadWithContent, SlimPayload, plan_is_bulky, slim_plan_extras,
    truncate_list_text,
};

pub(super) fn artifact_is_listed(artifact: &Artifact) -> bool {
    artifact.deleted_at.is_none() && !clarp_artifacts::model::is_retired_artifact_type(&artifact.kind)
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let finalized = Sha256::digest(bytes);
    let mut out = String::with_capacity(finalized.len() * 2);
    for byte in finalized {
        let _ = write!(out, "{byte:02x}");
    }
    out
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

