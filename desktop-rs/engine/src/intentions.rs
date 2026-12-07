//! Live Intentions state per Host, SSE live refresh, filter/search state,
//! and accountability mutations (`PUT /intentions/{id}`, `DELETE /intentions/{id}`,
//! `POST /intentions/promote`, `POST /intentions/merge`).

use clarp_core::intentions::{
    self, IntentionFilter, IntentionItem, IntentionStatus, IntentionsPayload, IntentionsSummary,
};
use clarp_core::json::Object;
use clarp_core::modules::ClarpModule;
use clarp_net::SseSignal;
use serde_json::{Value, json};

use crate::{Change, Engine};

#[derive(Default)]
pub(crate) struct Intentions {
    payload: IntentionsPayload,
    filter: IntentionFilter,
    query: String,
    selected_id: String,
    loading: bool,
    mutating: bool,
    error: String,
    notice: String,
    evidence_gate_id: String,
    evidence_gate_message: String,
    generation: u64,
    loaded: bool,
    endpoint_host: String,
}

impl Intentions {
    fn reset_for_host(&mut self, host: &str) {
        self.payload = IntentionsPayload::default();
        self.selected_id.clear();
        self.loading = false;
        self.mutating = false;
        self.error.clear();
        self.notice.clear();
        self.evidence_gate_id.clear();
        self.evidence_gate_message.clear();
        self.generation += 1;
        self.loaded = false;
        self.endpoint_host = host.to_owned();
    }
}

impl Engine {
    // ---- queries ---------------------------------------------------------

    pub fn intentions_payload(&self) -> &IntentionsPayload {
        &self.intentions.payload
    }

    pub fn intentions(&self) -> &[IntentionItem] {
        &self.intentions.payload.items
    }

    pub fn uncaptured_intentions(&self) -> &[IntentionItem] {
        &self.intentions.payload.uncaptured_activity
    }

    pub fn intentions_summary(&self) -> &IntentionsSummary {
        &self.intentions.payload.summary
    }

    pub fn intentions_filter(&self) -> IntentionFilter {
        self.intentions.filter
    }

    pub fn intentions_query(&self) -> &str {
        &self.intentions.query
    }

    pub fn selected_intention_id(&self) -> &str {
        &self.intentions.selected_id
    }

    pub fn selected_intention(&self) -> Option<&IntentionItem> {
        let id = self.intentions.selected_id.as_str();
        if id.is_empty() {
            return None;
        }
        self.intentions
            .payload
            .items
            .iter()
            .chain(self.intentions.payload.uncaptured_activity.iter())
            .find(|item| item.id == id)
    }

    pub fn filtered_intentions(&self) -> Vec<&IntentionItem> {
        let filter = self.intentions.filter;
        let query = self.intentions.query.as_str();
        self.intentions
            .payload
            .items
            .iter()
            .filter(|item| filter.matches(item) && item.matches_query(query))
            .collect()
    }

    pub fn filtered_uncaptured_intentions(&self) -> Vec<&IntentionItem> {
        let filter = self.intentions.filter;
        let query = self.intentions.query.as_str();
        self.intentions
            .payload
            .uncaptured_activity
            .iter()
            .filter(|item| {
                (filter == IntentionFilter::All || filter.matches(item)) && item.matches_query(query)
            })
            .collect()
    }

    pub fn intentions_loading(&self) -> bool {
        self.intentions.loading
    }

    pub fn intentions_mutating(&self) -> bool {
        self.intentions.mutating
    }

    pub fn intentions_error(&self) -> &str {
        &self.intentions.error
    }

    pub fn intentions_notice(&self) -> &str {
        &self.intentions.notice
    }

    pub fn intentions_evidence_gate(&self) -> Option<(&str, &str)> {
        if self.intentions.evidence_gate_id.is_empty() {
            None
        } else {
            Some((
                &self.intentions.evidence_gate_id,
                &self.intentions.evidence_gate_message,
            ))
        }
    }

    pub fn intentions_attention_count(&self) -> usize {
        self.intentions.payload.summary.attention
    }

    // ---- commands --------------------------------------------------------

    pub fn load_intentions(&mut self) {
        if !self.module_enabled(ClarpModule::Intentions) {
            if self.intentions.loading || !self.intentions.payload.items.is_empty() || !self.intentions.error.is_empty() {
                let host = self.base_url.clone();
                self.intentions.reset_for_host(&host);
                self.changes.push(Change::Intentions);
            }
            return;
        }
        if self.intentions.endpoint_host != self.base_url {
            let host = self.base_url.clone();
            self.intentions.reset_for_host(&host);
        }
        self.intentions.generation += 1;
        self.intentions.loading = true;
        self.intentions.error.clear();
        self.changes.push(Change::Intentions);
        self.api
            .list_intentions(&format!("intentions-list:{}", self.intentions.generation));
    }

    pub fn set_intentions_filter(&mut self, filter: IntentionFilter) {
        if self.intentions.filter != filter {
            self.intentions.filter = filter;
            self.changes.push(Change::Intentions);
        }
    }

    pub fn set_intentions_query(&mut self, query: &str) {
        if self.intentions.query != query {
            self.intentions.query = query.to_owned();
            self.changes.push(Change::Intentions);
        }
    }

    pub fn select_intention(&mut self, id: &str) {
        if self.intentions.selected_id != id {
            self.intentions.selected_id = id.to_owned();
            self.intentions.evidence_gate_id.clear();
            self.intentions.evidence_gate_message.clear();
            self.changes.push(Change::Intentions);
        }
    }

    pub fn clear_intentions_notice(&mut self) {
        if !self.intentions.notice.is_empty() {
            self.intentions.notice.clear();
            self.changes.push(Change::Intentions);
        }
    }

    pub fn clear_intentions_evidence_gate(&mut self) {
        if !self.intentions.evidence_gate_id.is_empty() {
            self.intentions.evidence_gate_id.clear();
            self.intentions.evidence_gate_message.clear();
            self.changes.push(Change::Intentions);
        }
    }

    /// Updates an intention's lifecycle status (`PUT /intentions/{id}`).
    pub fn set_intention_status(
        &mut self,
        id: &str,
        status: IntentionStatus,
        force_without_evidence: bool,
    ) {
        let id = id.trim();
        if id.is_empty() || !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        self.intentions.mutating = true;
        self.intentions.error.clear();
        self.intentions.evidence_gate_id.clear();
        self.intentions.evidence_gate_message.clear();
        self.changes.push(Change::Intentions);
        let mut body = json!({
            "status": status.as_str(),
            "actor": "user",
        });
        if force_without_evidence {
            body["force_without_evidence"] = Value::Bool(true);
        }
        let tag = format!("intentions-action:status:{id}");
        self.api.upsert_intention(&tag, id, body);
    }

    /// Triages a captured intention (`PUT /intentions/{id}` with `status = "triaged"`).
    pub fn triage_intention(&mut self, id: &str, owner_session: Option<&str>) {
        let id = id.trim();
        if id.is_empty() || !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        self.intentions.mutating = true;
        self.intentions.error.clear();
        self.changes.push(Change::Intentions);
        let mut body = json!({
            "status": "triaged",
            "actor": "user",
        });
        if let Some(owner) = owner_session.map(str::trim).filter(|s| !s.is_empty()) {
            body["owner_session"] = Value::String(owner.to_owned());
        }
        self.api
            .upsert_intention(&format!("intentions-action:triage:{id}"), id, body);
    }

    /// Marks an intention complete (`PUT /intentions/{id}` with `status = "done"`).
    pub fn complete_intention(&mut self, id: &str, force_without_evidence: bool) {
        self.set_intention_status(id, IntentionStatus::Done, force_without_evidence);
    }

    /// Dismisses an intention cleanly (`PUT /intentions/{id}` with `status = "closed"`).
    pub fn dismiss_intention(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() || !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        self.intentions.mutating = true;
        self.intentions.error.clear();
        self.intentions.evidence_gate_id.clear();
        self.intentions.evidence_gate_message.clear();
        self.changes.push(Change::Intentions);
        let body = json!({
            "status": "closed",
            "actor": "user",
            "note": "Dismissed from desktop",
        });
        self.api
            .upsert_intention(&format!("intentions-action:dismiss:{id}"), id, body);
    }

    /// Permanently deletes a tracked intention (`DELETE /intentions/{id}`).
    pub fn delete_intention(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() || !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        self.intentions.mutating = true;
        self.intentions.error.clear();
        self.intentions.evidence_gate_id.clear();
        self.intentions.evidence_gate_message.clear();
        self.changes.push(Change::Intentions);
        self.api
            .delete_intention(&format!("intentions-action:delete:{id}"), id);
    }

    /// Promotes an uncaptured live goal/plan into a tracked intention (`POST /intentions/promote`).
    pub fn promote_intention(&mut self, projected_id: &str, linked_plan_id: &str) {
        let projected_id = projected_id.trim();
        if projected_id.is_empty() || !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        self.intentions.mutating = true;
        self.intentions.error.clear();
        self.changes.push(Change::Intentions);
        let mut body = json!({
            "projected_id": projected_id,
            "actor": "user",
        });
        if !linked_plan_id.trim().is_empty() {
            body["linked_plan_id"] = Value::String(linked_plan_id.trim().to_owned());
        }
        self.api
            .promote_intention(&format!("intentions-action:promote:{projected_id}"), body);
    }

    /// Merges a fragment intention into a target intention (`POST /intentions/merge`).
    pub fn merge_intentions(&mut self, source_id: &str, target_id: &str) {
        let (source_id, target_id) = (source_id.trim(), target_id.trim());
        if source_id.is_empty() || target_id.is_empty() || source_id == target_id || !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        self.intentions.mutating = true;
        self.intentions.error.clear();
        self.changes.push(Change::Intentions);
        let body = json!({
            "source_id": source_id,
            "target_id": target_id,
            "actor": "user",
        });
        self.api
            .merge_intentions(&format!("intentions-action:merge:{target_id}"), body);
    }

    // ---- replies & SSE ---------------------------------------------------

    pub(crate) fn intentions_json(&mut self, tag: &str, object: &Object) -> bool {
        if let Some(generation) = tag.strip_prefix("intentions-list:") {
            if generation.parse::<u64>().ok() != Some(self.intentions.generation) {
                return true;
            }
            let payload = intentions::parse_payload(object);
            let selected = self.intentions.selected_id.clone();
            let exists = !selected.is_empty()
                && payload
                    .items
                    .iter()
                    .chain(payload.uncaptured_activity.iter())
                    .any(|item| item.id == selected);
            self.intentions.payload = payload;
            self.intentions.loading = false;
            self.intentions.loaded = true;
            self.intentions.error.clear();
            if !exists {
                self.intentions.selected_id.clear();
            }
            self.changes.push(Change::Intentions);
            return true;
        }
        if let Some(rest) = tag.strip_prefix("intentions-action:") {
            let (kind, target) = rest.split_once(':').unwrap_or((rest, ""));
            self.intentions.mutating = false;
            self.intentions.error.clear();
            self.intentions.evidence_gate_id.clear();
            self.intentions.evidence_gate_message.clear();
            if kind == "delete" && self.intentions.selected_id == target {
                self.intentions.selected_id.clear();
            } else if matches!(kind, "promote" | "merge")
                && let Some(new_id) = object.get("id").and_then(Value::as_str)
                && !new_id.is_empty()
            {
                self.intentions.selected_id = new_id.to_owned();
            }
            self.intentions.notice = match kind {
                "dismiss" => "Intention dismissed".to_owned(),
                "delete" => "Intention deleted".to_owned(),
                "triage" => "Intention triaged".to_owned(),
                "promote" => "Promoted to saved intention".to_owned(),
                "merge" => "Merged intentions".to_owned(),
                _ => "Intention updated".to_owned(),
            };
            self.changes.push(Change::Intentions);
            self.load_intentions();
            return true;
        }
        false
    }

    pub(crate) fn intentions_failure(
        &mut self,
        tag: &str,
        message: &str,
        status: u16,
        detail: &str,
    ) -> bool {
        if let Some(generation) = tag.strip_prefix("intentions-list:") {
            if generation.parse::<u64>().ok() != Some(self.intentions.generation) {
                return true;
            }
            self.intentions.loading = false;
            self.intentions.error = detail.to_owned();
            self.changes.push(Change::Intentions);
            return true;
        }
        if let Some(rest) = tag.strip_prefix("intentions-action:") {
            let (_kind, target) = rest.split_once(':').unwrap_or((rest, ""));
            self.intentions.mutating = false;
            if intentions::is_evidence_required_error(status, message)
                || intentions::is_evidence_required_error(status, detail)
            {
                self.intentions.evidence_gate_id = target.to_owned();
                self.intentions.evidence_gate_message =
                    "Completion requires attached evidence (commit, PR, build, screenshot, or note). You can override explicitly.".to_owned();
            } else {
                self.intentions.error = detail.to_owned();
            }
            self.changes.push(Change::Intentions);
            return true;
        }
        false
    }

    pub(crate) fn intentions_sse(&mut self, signal: &SseSignal) {
        if !self.module_enabled(ClarpModule::Intentions) {
            return;
        }
        match signal {
            SseSignal::Connected(true) => {
                if self.intentions.endpoint_host != self.base_url {
                    let host = self.base_url.clone();
                    self.intentions.reset_for_host(&host);
                    self.changes.push(Change::Intentions);
                } else if self.intentions.loaded && !self.intentions.loading {
                    self.load_intentions();
                }
            }
            SseSignal::Event(event) => {
                let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
                let relevant = matches!(
                    kind,
                    "intentions-updated"
                        | "intention-updated"
                        | "goal-updated"
                        | "plan-updated"
                ) || (self.intentions.loaded
                    && matches!(kind, "artifact-updated" | "message-sent" | "turn-completed"));
                if relevant && self.intentions.loaded && !self.intentions.loading {
                    self.load_intentions();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clarp_core::settings::Settings;
    use crate::Config;

    fn test_engine() -> Engine {
        Engine::new(
            Config {
                base_url: "http://127.0.0.1:1".into(),
                token: String::new(),
                settings: Settings::in_memory(),
                workspace_store: None,
                keyring: false,
                transcript_cache: None,
                form_events: None,
            },
            || {},
        )
        .expect("engine")
    }

    #[test]
    fn intentions_reply_filtering_selection_and_evidence_gate() {
        let mut engine = test_engine();
        engine.intentions.generation = 1;
        let payload = json!({
            "items": [
                {
                    "id": "int-1",
                    "title": "Fix desktop parity",
                    "status": "active",
                    "owner_session": "neon-fixer",
                    "owner_name": "Neon Fixer",
                    "checkpoint": "In progress",
                    "source_prompts": ["Bring desktop up to parity"],
                    "updated_at": 200
                },
                {
                    "id": "int-2",
                    "title": "Shipped feature",
                    "status": "done",
                    "evidence": [{"kind": "commit", "label": "deadbeef", "target": "deadbeef"}],
                    "updated_at": 100
                }
            ],
            "uncaptured_activity": [],
            "updated_at": 300
        });
        assert!(engine.intentions_json("intentions-list:1", payload.as_object().unwrap()));
        assert_eq!(engine.intentions().len(), 2);
        assert_eq!(engine.filtered_intentions().len(), 1);
        assert_eq!(engine.filtered_intentions()[0].id, "int-1");

        engine.set_intentions_filter(IntentionFilter::Done);
        assert_eq!(engine.filtered_intentions().len(), 1);
        assert_eq!(engine.filtered_intentions()[0].id, "int-2");

        engine.set_intentions_filter(IntentionFilter::All);
        assert_eq!(engine.filtered_intentions().len(), 2);

        engine.select_intention("int-1");
        assert_eq!(engine.selected_intention().map(|i| i.id.as_str()), Some("int-1"));

        // Evidence-required 400 surfaces gate instead of generic error.
        assert!(engine.intentions_failure(
            "intentions-action:status:int-1",
            r#"{"error":"evidence_required"}"#,
            400,
            "evidence_required (HTTP 400)",
        ));
        assert_eq!(engine.intentions_evidence_gate().map(|(id, _)| id), Some("int-1"));
        assert!(engine.intentions_error().is_empty());
    }
}
