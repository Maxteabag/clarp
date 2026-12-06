//! First-class saved user intentions (`GET /intentions`, `PUT /intentions/{id}`,
//! `DELETE /intentions/{id}`, `POST /intentions/merge`, `POST /intentions/promote`).
//!
//! Lenient wire parsing, canonical status normalization, real-progress resolution
//! (never fabricated from status), filtering, and deterministic sort order matching
//! the Host and iOS client.

use serde_json::Value;

use crate::json::{self, Object};

/// Canonical lifecycle status for a saved user intention or projected activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IntentionStatus {
    #[default]
    Captured,
    Triaged,
    Active,
    Verify,
    Blocked,
    Done,
    Closed,
    Dismissed,
}

impl IntentionStatus {
    /// Normalizes canonical and legacy/alias status strings from the Host.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "captured" | "open" | "new" | "inbox" | "queued" | "pending" => Self::Captured,
            "triaged" | "triage" | "planned" | "assigned" => Self::Triaged,
            "active" | "partial" | "in_progress" | "in-progress" | "running" | "working" => {
                Self::Active
            }
            "verify" | "verifying" | "review" | "in_review" | "in-review" => Self::Verify,
            "blocked" | "paused" | "failed" | "limited" | "usage_limited" | "budget_limited" => {
                Self::Blocked
            }
            "done" | "completed" | "complete" | "answered" | "closed_with_evidence" => Self::Done,
            "closed" | "closed_superseded" | "superseded" | "cancelled" | "canceled" | "merged" => {
                Self::Closed
            }
            "dismissed" => Self::Dismissed,
            _ => Self::Captured,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Captured => "captured",
            Self::Triaged => "triaged",
            Self::Active => "active",
            Self::Verify => "verify",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Closed => "closed",
            Self::Dismissed => "dismissed",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Captured => "Captured",
            Self::Triaged => "Triaged",
            Self::Active => "Active",
            Self::Verify => "Verify",
            Self::Blocked => "Blocked",
            Self::Done => "Done",
            Self::Closed => "Closed",
            Self::Dismissed => "Dismissed",
        }
    }

    /// Sort priority matching the Host (`blocked` and `verify` first, finished last).
    pub const fn sort_rank(self) -> u8 {
        match self {
            Self::Blocked => 0,
            Self::Verify => 1,
            Self::Active => 2,
            Self::Triaged => 3,
            Self::Captured => 4,
            Self::Done => 5,
            Self::Closed => 6,
            Self::Dismissed => 7,
        }
    }

    pub const fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Closed | Self::Dismissed)
    }

    /// Only blocked or verify intentions need explicit user attention.
    pub const fn needs_attention(self) -> bool {
        matches!(self, Self::Blocked | Self::Verify)
    }

    /// Triaged and active work currently in flight.
    pub const fn is_in_flight(self) -> bool {
        matches!(self, Self::Triaged | Self::Active)
    }

    /// Visual tone token for UI badges (`"danger"`, `"warning"`, `"accent"`, `"success"`, `"muted"`).
    pub const fn tone(self) -> &'static str {
        match self {
            Self::Blocked => "danger",
            Self::Verify => "warning",
            Self::Active | Self::Triaged => "accent",
            Self::Done => "success",
            Self::Captured | Self::Closed | Self::Dismissed => "muted",
        }
    }
}

/// Filter tabs on the Intentions screen (`Active` / `Needs check` / `All` / `Done`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IntentionFilter {
    #[default]
    Active,
    NeedsCheck,
    All,
    Done,
}

impl IntentionFilter {
    pub const ALL: [Self; 4] = [Self::Active, Self::NeedsCheck, Self::Done, Self::All];

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" | "open" => Self::Active,
            "attention" | "needs_check" | "needs-check" | "check" => Self::NeedsCheck,
            "done" | "finished" | "closed" => Self::Done,
            "all" => Self::All,
            _ => Self::Active,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::NeedsCheck => "attention",
            Self::All => "all",
            Self::Done => "done",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::NeedsCheck => "Needs check",
            Self::All => "All",
            Self::Done => "Done",
        }
    }

    pub fn matches(self, item: &IntentionItem) -> bool {
        match self {
            Self::Active => !item.status.is_finished(),
            Self::NeedsCheck => item.status.needs_attention(),
            Self::All => true,
            Self::Done => item.status.is_finished(),
        }
    }
}

/// One evidence link, commit, PR, build, screenshot, or verification note attached to an intention.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IntentionEvidence {
    pub kind: String,
    pub label: String,
    pub target: String,
}

impl IntentionEvidence {
    pub fn display_label(&self) -> &str {
        if !self.label.is_empty() {
            &self.label
        } else {
            &self.target
        }
    }

    pub fn web_url(&self) -> Option<&str> {
        let trimmed = self.target.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            Some(trimmed)
        } else {
            None
        }
    }
}

/// One immutable user prompt captured at Host ingress and attached to an intention.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptEntry {
    pub id: String,
    pub text: String,
    pub session: String,
    pub timestamp_ms: i64,
    pub message_id: String,
}

/// One status transition event on an intention's audit trail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusHistoryEntry {
    pub status: IntentionStatus,
    pub at_ms: i64,
    pub actor: String,
    pub note: String,
}

/// A tracked user intention (`source == "tracked"`) or projected live goal (`source == "projected"`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IntentionItem {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub status: IntentionStatus,
    pub source: String,
    pub source_prompts: Vec<String>,
    pub prompt_entries: Vec<PromptEntry>,
    pub status_history: Vec<StatusHistoryEntry>,
    pub owner_session: String,
    pub owner_name: String,
    pub worker_sessions: Vec<String>,
    pub live_state: String,
    pub progress: Option<f64>,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub checkpoint: String,
    pub evidence: Vec<IntentionEvidence>,
    pub linked_plan_id: String,
    pub superseded_by: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl IntentionItem {
    pub fn is_tracked(&self) -> bool {
        self.source.is_empty() || self.source.eq_ignore_ascii_case("tracked")
    }

    pub fn is_projected(&self) -> bool {
        !self.is_tracked()
    }

    pub fn is_live_working(&self) -> bool {
        matches!(
            self.live_state.trim().to_ascii_lowercase().as_str(),
            "working" | "running" | "helper_working" | "job_running"
        )
    }

    pub fn effective_owner_label(&self) -> &str {
        if !self.owner_name.is_empty() {
            &self.owner_name
        } else if !self.owner_session.is_empty() {
            &self.owner_session
        } else {
            "Unassigned"
        }
    }

    /// Real progress clamped to `0.0..=1.0`, or `None` when no step counts, explicit progress,
    /// or evidenced completion exist. Never fabricates percentages from status alone.
    pub fn effective_progress(&self) -> Option<f64> {
        if self.total_steps > 0 {
            let ratio = self.completed_steps as f64 / self.total_steps as f64;
            Some(if ratio.is_nan() { 0.0 } else { ratio.clamp(0.0, 1.0) })
        } else if let Some(p) = self.progress {
            if p.is_finite() {
                Some(p.clamp(0.0, 1.0))
            } else {
                None
            }
        } else if self.status == IntentionStatus::Done && !self.evidence.is_empty() {
            Some(1.0)
        } else {
            None
        }
    }

    /// Unified immutable source prompts, falling back to `source_prompts` on older payloads.
    pub fn all_prompt_entries(&self) -> Vec<PromptEntry> {
        if !self.prompt_entries.is_empty() {
            return self.prompt_entries.clone();
        }
        self.source_prompts
            .iter()
            .enumerate()
            .map(|(idx, text)| PromptEntry {
                id: format!("legacy-{idx}"),
                text: text.clone(),
                session: self.owner_session.clone(),
                timestamp_ms: if self.created_at > 0 {
                    self.created_at
                } else {
                    self.updated_at
                },
                message_id: String::new(),
            })
            .collect()
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        let has = |s: &str| s.to_ascii_lowercase().contains(&q);
        has(&self.id)
            || has(&self.title)
            || has(&self.summary)
            || has(&self.checkpoint)
            || has(&self.owner_name)
            || has(&self.owner_session)
            || self.worker_sessions.iter().any(|w| has(w))
            || self.source_prompts.iter().any(|p| has(p))
            || self.prompt_entries.iter().any(|p| has(&p.text))
            || self
                .evidence
                .iter()
                .any(|e| has(&e.label) || has(&e.target) || has(&e.kind))
    }
}

/// Summary counts returned by `GET /intentions` (or computed locally as fallback).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IntentionsSummary {
    pub total: usize,
    pub captured: usize,
    pub triaged: usize,
    pub active: usize,
    pub verify: usize,
    pub blocked: usize,
    pub done: usize,
    pub closed: usize,
    pub dismissed: usize,
    pub in_flight: usize,
    pub attention: usize,
    pub uncaptured_count: usize,
}

impl IntentionsSummary {
    pub fn compute(items: &[IntentionItem], uncaptured_count: usize) -> Self {
        let mut s = Self {
            total: items.len(),
            uncaptured_count,
            ..Self::default()
        };
        for item in items {
            match item.status {
                IntentionStatus::Captured => s.captured += 1,
                IntentionStatus::Triaged => s.triaged += 1,
                IntentionStatus::Active => s.active += 1,
                IntentionStatus::Verify => s.verify += 1,
                IntentionStatus::Blocked => s.blocked += 1,
                IntentionStatus::Done => s.done += 1,
                IntentionStatus::Closed => s.closed += 1,
                IntentionStatus::Dismissed => s.dismissed += 1,
            }
        }
        s.in_flight = s.triaged + s.active;
        s.attention = s.blocked + s.verify;
        s
    }

    pub fn active_open_count(&self) -> usize {
        self.captured + self.triaged + self.active + self.verify + self.blocked
    }

    pub fn finished_count(&self) -> usize {
        self.done + self.closed + self.dismissed
    }
}

/// Full `GET /intentions` payload.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IntentionsPayload {
    pub items: Vec<IntentionItem>,
    pub uncaptured_activity: Vec<IntentionItem>,
    pub summary: IntentionsSummary,
    pub updated_at: i64,
}

/// Deterministic sort order matching the Host: status rank, newest `updated_at`, then `id`.
pub fn sort_items(items: &mut [IntentionItem]) {
    items.sort_by(|a, b| {
        a.status
            .sort_rank()
            .cmp(&b.status.sort_rank())
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Returns true when a Host 400 error body indicates the `evidence_required` completion gate.
pub fn is_evidence_required_error(status: u16, message: &str) -> bool {
    status == 400
        && (message.to_ascii_lowercase().contains("evidence_required")
            || message
                .to_ascii_lowercase()
                .contains("without attached evidence"))
}

fn string_list(object: &Object, key: &str) -> Vec<String> {
    object
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_evidence(value: &Value) -> Option<IntentionEvidence> {
    let obj = value.as_object()?;
    let kind = json::string(obj, "kind");
    let label = json::string(obj, "label");
    let target = json::string(obj, "target");
    if label.is_empty() && target.is_empty() {
        return None;
    }
    Some(IntentionEvidence {
        kind: if kind.is_empty() { "note".to_owned() } else { kind },
        label,
        target,
    })
}

fn parse_prompt_entry(value: &Value) -> Option<PromptEntry> {
    let obj = value.as_object()?;
    let text = json::string(obj, "text");
    if text.trim().is_empty() {
        return None;
    }
    let timestamp_ms = json::integer(obj, "timestamp_ms");
    let id = json::string(obj, "id");
    Some(PromptEntry {
        id: if id.is_empty() {
            format!("{timestamp_ms}-{}", text.chars().take(16).collect::<String>())
        } else {
            id
        },
        text,
        session: json::string(obj, "session"),
        timestamp_ms,
        message_id: json::string(obj, "message_id"),
    })
}

fn parse_status_history(value: &Value) -> Option<StatusHistoryEntry> {
    let obj = value.as_object()?;
    let raw = json::string(obj, "status");
    if raw.is_empty() {
        return None;
    }
    Some(StatusHistoryEntry {
        status: IntentionStatus::parse(&raw),
        at_ms: json::integer(obj, "at_ms"),
        actor: json::string(obj, "actor"),
        note: json::string(obj, "note"),
    })
}

/// Leniently parses a single `IntentionView` JSON object.
pub fn parse_item(value: &Value) -> Option<IntentionItem> {
    let obj = value.as_object()?;
    let id = json::string(obj, "id");
    if id.is_empty() {
        return None;
    }
    let title = json::string(obj, "title");
    let status = IntentionStatus::parse(&json::string(obj, "status"));
    let source = json::string(obj, "source");
    let source_prompts = string_list(obj, "source_prompts");
    let prompt_entries = obj
        .get("prompt_entries")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_prompt_entry).collect())
        .unwrap_or_default();
    let status_history = obj
        .get("status_history")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_status_history).collect())
        .unwrap_or_default();
    let evidence = obj
        .get("evidence")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_evidence).collect())
        .unwrap_or_default();
    let progress = obj.get("progress").and_then(Value::as_f64);
    let completed_steps = json::integer(obj, "completed_steps").max(0) as usize;
    let total_steps = json::integer(obj, "total_steps").max(0) as usize;
    let superseded_by = obj
        .get("superseded_by")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(IntentionItem {
        id: id.clone(),
        title: if title.is_empty() { id } else { title },
        summary: json::string(obj, "summary"),
        status,
        source: if source.is_empty() {
            "tracked".to_owned()
        } else {
            source
        },
        source_prompts,
        prompt_entries,
        status_history,
        owner_session: json::string(obj, "owner_session"),
        owner_name: json::string(obj, "owner_name"),
        worker_sessions: string_list(obj, "worker_sessions"),
        live_state: json::string(obj, "live_state"),
        progress,
        completed_steps,
        total_steps,
        checkpoint: json::string(obj, "checkpoint"),
        evidence,
        linked_plan_id: json::string(obj, "linked_plan_id"),
        superseded_by,
        created_at: json::integer(obj, "created_at"),
        updated_at: json::integer(obj, "updated_at"),
    })
}

fn parse_summary(object: &Object) -> IntentionsSummary {
    let u = |k: &str| json::integer(object, k).max(0) as usize;
    IntentionsSummary {
        total: u("total"),
        captured: u("captured"),
        triaged: u("triaged"),
        active: u("active"),
        verify: u("verify"),
        blocked: u("blocked"),
        done: u("done"),
        closed: u("closed"),
        dismissed: u("dismissed"),
        in_flight: u("in_flight"),
        attention: u("attention"),
        uncaptured_count: u("uncaptured_count"),
    }
}

/// Leniently parses a `GET /intentions` response object (supports canonical `items` +
/// `uncaptured_activity` as well as legacy `intentions` envelopes).
pub fn parse_payload(object: &Object) -> IntentionsPayload {
    let mut items: Vec<IntentionItem> = Vec::new();
    let mut uncaptured: Vec<IntentionItem> = Vec::new();

    if let Some(arr) = object.get("items").and_then(Value::as_array) {
        items = arr.iter().filter_map(parse_item).collect();
        if let Some(unc) = object.get("uncaptured_activity").and_then(Value::as_array) {
            uncaptured = unc
                .iter()
                .filter_map(parse_item)
                .map(|mut item| {
                    if item.source.is_empty() || item.source == "tracked" {
                        item.source = "projected".to_owned();
                    }
                    item
                })
                .collect();
        }
    } else if let Some(arr) = object.get("intentions").and_then(Value::as_array) {
        for item in arr.iter().filter_map(parse_item) {
            if item.is_tracked() {
                items.push(item);
            } else {
                uncaptured.push(item);
            }
        }
    }

    sort_items(&mut items);
    sort_items(&mut uncaptured);

    let summary = object
        .get("summary")
        .and_then(Value::as_object)
        .map(parse_summary)
        .unwrap_or_else(|| IntentionsSummary::compute(&items, uncaptured.len()));

    IntentionsPayload {
        items,
        uncaptured_activity: uncaptured,
        summary,
        updated_at: json::integer(object, "updated_at"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_normalization_handles_canonical_and_legacy_values() {
        assert_eq!(IntentionStatus::parse("captured"), IntentionStatus::Captured);
        assert_eq!(IntentionStatus::parse("OPEN"), IntentionStatus::Captured);
        assert_eq!(IntentionStatus::parse("triaged"), IntentionStatus::Triaged);
        assert_eq!(IntentionStatus::parse("planned"), IntentionStatus::Triaged);
        assert_eq!(IntentionStatus::parse("in_progress"), IntentionStatus::Active);
        assert_eq!(IntentionStatus::parse("working"), IntentionStatus::Active);
        assert_eq!(IntentionStatus::parse("review"), IntentionStatus::Verify);
        assert_eq!(IntentionStatus::parse("usage_limited"), IntentionStatus::Blocked);
        assert_eq!(IntentionStatus::parse("completed"), IntentionStatus::Done);
        assert_eq!(IntentionStatus::parse("closed_superseded"), IntentionStatus::Closed);
        assert_eq!(IntentionStatus::parse("dismissed"), IntentionStatus::Dismissed);
        assert_eq!(IntentionStatus::parse("something_unknown"), IntentionStatus::Captured);
    }

    #[test]
    fn filter_tabs_match_active_all_done_and_needs_check() {
        let mk = |status: IntentionStatus| IntentionItem {
            id: status.as_str().into(),
            status,
            ..IntentionItem::default()
        };
        let captured = mk(IntentionStatus::Captured);
        let active = mk(IntentionStatus::Active);
        let blocked = mk(IntentionStatus::Blocked);
        let verify = mk(IntentionStatus::Verify);
        let done = mk(IntentionStatus::Done);
        let closed = mk(IntentionStatus::Closed);
        let dismissed = mk(IntentionStatus::Dismissed);

        assert!(IntentionFilter::Active.matches(&captured));
        assert!(IntentionFilter::Active.matches(&active));
        assert!(IntentionFilter::Active.matches(&blocked));
        assert!(!IntentionFilter::Active.matches(&done));
        assert!(!IntentionFilter::Active.matches(&closed));
        assert!(!IntentionFilter::Active.matches(&dismissed));

        assert!(IntentionFilter::NeedsCheck.matches(&blocked));
        assert!(IntentionFilter::NeedsCheck.matches(&verify));
        assert!(!IntentionFilter::NeedsCheck.matches(&captured));
        assert!(!IntentionFilter::NeedsCheck.matches(&active));

        assert!(IntentionFilter::Done.matches(&done));
        assert!(IntentionFilter::Done.matches(&closed));
        assert!(IntentionFilter::Done.matches(&dismissed));
        assert!(!IntentionFilter::Done.matches(&active));

        for item in [&captured, &active, &blocked, &done, &closed, &dismissed] {
            assert!(IntentionFilter::All.matches(item));
        }
    }

    #[test]
    fn sort_order_matches_host_rank_then_updated_desc_then_id() {
        let mut list = vec![
            IntentionItem { id: "d1".into(), status: IntentionStatus::Done, updated_at: 900, ..Default::default() },
            IntentionItem { id: "a1".into(), status: IntentionStatus::Active, updated_at: 100, ..Default::default() },
            IntentionItem { id: "a2".into(), status: IntentionStatus::Active, updated_at: 500, ..Default::default() },
            IntentionItem { id: "b1".into(), status: IntentionStatus::Blocked, updated_at: 50, ..Default::default() },
            IntentionItem { id: "v1".into(), status: IntentionStatus::Verify, updated_at: 10, ..Default::default() },
        ];
        sort_items(&mut list);
        let ids: Vec<&str> = list.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["b1", "v1", "a2", "a1", "d1"]);
    }

    #[test]
    fn parse_payload_reads_full_host_schema_and_real_progress() {
        let raw = json!({
            "items": [
                {
                    "id": "int-101",
                    "title": "Ship Intentions on desktop",
                    "summary": "Bring desktop-rs to parity",
                    "status": "active",
                    "source": "tracked",
                    "source_prompts": ["Add Intentions to desktop"],
                    "prompt_entries": [
                        {"id": "pe-1", "text": "Add Intentions to desktop", "session": "neon-fixer", "timestamp_ms": 1700000000000i64, "message_id": "m1"}
                    ],
                    "status_history": [
                        {"status": "captured", "at_ms": 1700000000000i64, "actor": "host-ingress", "note": ""},
                        {"status": "active", "at_ms": 1700000010000i64, "actor": "agent:neon-fixer", "note": "Started"}
                    ],
                    "owner_session": "neon-fixer",
                    "owner_name": "Neon Fixer",
                    "worker_sessions": ["nf-desktop-intentions-dashboards"],
                    "live_state": "working",
                    "completed_steps": 2,
                    "total_steps": 4,
                    "checkpoint": "Core models done",
                    "evidence": [
                        {"kind": "commit", "label": "abc1234", "target": "https://github.com/Maxteabag/clarp/commit/abc1234"}
                    ],
                    "linked_plan_id": "plan-9",
                    "created_at": 1700000000000i64,
                    "updated_at": 1700000020000i64
                },
                {
                    "id": "int-102",
                    "title": "Bare captured item",
                    "status": "captured",
                    "updated_at": 1700000005000i64
                }
            ],
            "uncaptured_activity": [
                {
                    "id": "goal:p1",
                    "title": "Unlinked goal",
                    "status": "active",
                    "source": "projected",
                    "owner_session": "mike",
                    "owner_name": "Mike",
                    "updated_at": 1700000015000i64
                }
            ],
            "updated_at": 1700000099000i64
        });
        let payload = parse_payload(raw.as_object().unwrap());
        assert_eq!(payload.items.len(), 2);
        assert_eq!(payload.uncaptured_activity.len(), 1);
        assert_eq!(payload.items[0].id, "int-101");
        assert_eq!(payload.items[0].effective_progress(), Some(0.5));
        assert!(payload.items[0].is_live_working());
        assert_eq!(payload.items[0].all_prompt_entries().len(), 1);
        assert_eq!(payload.items[0].evidence[0].web_url(), Some("https://github.com/Maxteabag/clarp/commit/abc1234"));
        assert_eq!(payload.items[1].effective_progress(), None);
        assert_eq!(payload.summary.total, 2);
        assert_eq!(payload.summary.active, 1);
        assert_eq!(payload.summary.captured, 1);
        assert_eq!(payload.summary.uncaptured_count, 1);
        assert!(payload.items[0].matches_query("neon"));
        assert!(payload.items[0].matches_query("abc1234"));
        assert!(!payload.items[0].matches_query("unrelated"));
    }

    #[test]
    fn detects_host_evidence_required_gate() {
        assert!(is_evidence_required_error(400, r#"{"error":"evidence_required"}"#));
        assert!(is_evidence_required_error(400, "Cannot mark intention done without attached evidence"));
        assert!(!is_evidence_required_error(500, "evidence_required"));
    }
}
