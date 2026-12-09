//! Custom Host Dashboards state, active dashboard hydration, live refresh,
//! action dispatch (`POST /dashboards/{id}/action`), deletion (`DELETE /dashboards/{id}`),
//! and SSE live updates.

use clarp_core::dashboards::{self, DashboardDetail, DashboardList, DashboardSummary};
use clarp_core::json::Object;
use clarp_core::modules::ClarpModule;
use clarp_net::SseSignal;
use serde_json::{Value, json};

use crate::{Change, Engine};

#[derive(Default)]
pub(crate) struct Dashboards {
    list: DashboardList,
    selected_id: String,
    active: Option<DashboardDetail>,
    list_loading: bool,
    detail_loading: bool,
    action_running: bool,
    error: String,
    toast: String,
    list_generation: u64,
    detail_generation: u64,
    loaded: bool,
    reload_nonce: u64,
    endpoint_host: String,
}

impl Dashboards {
    fn reset_for_host(&mut self, host: &str) {
        self.list = DashboardList::default();
        self.selected_id.clear();
        self.active = None;
        self.list_loading = false;
        self.detail_loading = false;
        self.action_running = false;
        self.error.clear();
        self.toast.clear();
        self.list_generation += 1;
        self.detail_generation += 1;
        self.loaded = false;
        self.endpoint_host = host.to_owned();
    }
}

impl Engine {
    // ---- queries ---------------------------------------------------------

    pub fn dashboards(&self) -> &[DashboardSummary] {
        &self.dashboards.list.dashboards
    }

    pub fn dashboards_dir(&self) -> &str {
        &self.dashboards.list.dir
    }

    pub fn selected_dashboard_id(&self) -> &str {
        &self.dashboards.selected_id
    }

    pub fn active_dashboard(&self) -> Option<&DashboardDetail> {
        self.dashboards.active.as_ref()
    }

    pub fn dashboards_loading(&self) -> bool {
        self.dashboards.list_loading || self.dashboards.detail_loading
    }

    pub fn dashboard_detail_loading(&self) -> bool {
        self.dashboards.detail_loading
    }

    pub fn dashboard_action_running(&self) -> bool {
        self.dashboards.action_running
    }

    pub fn dashboards_error(&self) -> &str {
        &self.dashboards.error
    }

    pub fn dashboards_toast(&self) -> &str {
        &self.dashboards.toast
    }

    pub fn dashboards_reload_nonce(&self) -> u64 {
        self.dashboards.reload_nonce
    }

    // ---- commands --------------------------------------------------------

    pub fn load_dashboards(&mut self) {
        if !self.module_enabled(ClarpModule::Dashboards) {
            if self.dashboards.list_loading || self.dashboards.detail_loading || !self.dashboards.list.dashboards.is_empty() || !self.dashboards.error.is_empty() {
                let host = self.base_url.clone();
                self.dashboards.reset_for_host(&host);
                self.changes.push(Change::Dashboards);
            }
            return;
        }
        if self.dashboards.endpoint_host != self.base_url {
            let host = self.base_url.clone();
            self.dashboards.reset_for_host(&host);
        }
        self.dashboards.list_generation += 1;
        self.dashboards.list_loading = true;
        self.dashboards.error.clear();
        self.changes.push(Change::Dashboards);
        self.api
            .list_dashboards(&format!("dashboards-list:{}", self.dashboards.list_generation));
    }

    pub fn select_dashboard(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() || !self.module_enabled(ClarpModule::Dashboards) {
            return;
        }
        let changed = self.dashboards.selected_id != id;
        self.dashboards.selected_id = id.to_owned();
        if changed {
            self.dashboards.active = None;
        }
        self.dashboards.detail_generation += 1;
        self.dashboards.detail_loading = true;
        self.dashboards.error.clear();
        self.changes.push(Change::Dashboards);
        self.api.get_dashboard(
            &format!("dashboards-detail:{}:{id}", self.dashboards.detail_generation),
            id,
        );
    }

    pub fn refresh_active_dashboard(&mut self) {
        let selected = self.dashboards.selected_id.clone();
        if selected.is_empty() {
            self.load_dashboards();
        } else {
            self.select_dashboard(&selected);
        }
    }

    pub fn run_dashboard_action(&mut self, id: &str, action: &str, payload: Value) {
        let (id, action) = (id.trim(), action.trim());
        if id.is_empty() || action.is_empty() || !self.module_enabled(ClarpModule::Dashboards) {
            return;
        }
        self.dashboards.action_running = true;
        self.dashboards.error.clear();
        self.changes.push(Change::Dashboards);
        self.api.run_dashboard_action(
            &format!("dashboards-action:{id}"),
            id,
            json!({ "action": action, "payload": payload }),
        );
    }

    pub fn delete_dashboard(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() || !self.module_enabled(ClarpModule::Dashboards) {
            return;
        }
        self.dashboards.action_running = true;
        self.dashboards.error.clear();
        self.changes.push(Change::Dashboards);
        self.api
            .delete_dashboard(&format!("dashboards-delete:{id}"), id);
    }

    pub fn clear_dashboards_toast(&mut self) {
        if !self.dashboards.toast.is_empty() {
            self.dashboards.toast.clear();
            self.changes.push(Change::Dashboards);
        }
    }

    pub fn set_dashboards_toast(&mut self, text: &str) {
        self.dashboards.toast = text.to_owned();
        self.changes.push(Change::Dashboards);
    }

    // ---- replies & SSE ---------------------------------------------------

    pub(crate) fn dashboards_json(&mut self, tag: &str, object: &Object) -> bool {
        if let Some(generation) = tag.strip_prefix("dashboards-list:") {
            if generation.parse::<u64>().ok() != Some(self.dashboards.list_generation) {
                return true;
            }
            let list = dashboards::parse_list(object);
            let selected = self.dashboards.selected_id.clone();
            let still_exists = !selected.is_empty()
                && list.dashboards.iter().any(|d| d.id == selected);
            let first = list.dashboards.first().map(|d| d.id.clone());
            self.dashboards.list = list;
            self.dashboards.list_loading = false;
            self.dashboards.loaded = true;
            self.dashboards.error.clear();
            self.changes.push(Change::Dashboards);

            if !still_exists {
                match first {
                    Some(first_id) => self.select_dashboard(&first_id),
                    None => {
                        self.dashboards.selected_id.clear();
                        self.dashboards.active = None;
                        self.dashboards.detail_loading = false;
                    }
                }
            } else if self.dashboards.active.as_ref().map(|d| d.summary.id.as_str())
                != Some(selected.as_str())
            {
                self.select_dashboard(&selected);
            }
            return true;
        }
        if let Some(rest) = tag.strip_prefix("dashboards-detail:") {
            let (generation, id) = rest.split_once(':').unwrap_or((rest, ""));
            if generation.parse::<u64>().ok() != Some(self.dashboards.detail_generation)
                || id != self.dashboards.selected_id
            {
                return true;
            }
            self.dashboards.active = dashboards::parse_detail(object);
            self.dashboards.detail_loading = false;
            self.dashboards.reload_nonce += 1;
            self.dashboards.error.clear();
            self.changes.push(Change::Dashboards);
            return true;
        }
        if let Some(id) = tag.strip_prefix("dashboards-action:") {
            let res = dashboards::parse_action_result(object);
            self.dashboards.action_running = false;
            if !res.message.is_empty() {
                self.dashboards.toast = res.message;
            } else if res.ok {
                self.dashboards.toast = format!("Ran {}", res.action);
            } else {
                self.dashboards.error = format!("Action {} failed", res.action);
            }
            self.changes.push(Change::Dashboards);
            if res.refresh && self.dashboards.selected_id == id {
                self.select_dashboard(id);
            }
            return true;
        }
        if let Some(id) = tag.strip_prefix("dashboards-delete:") {
            self.dashboards.action_running = false;
            if self.dashboards.selected_id == id {
                self.dashboards.selected_id.clear();
                self.dashboards.active = None;
            }
            self.dashboards.toast = "Dashboard deleted".to_owned();
            self.changes.push(Change::Dashboards);
            self.load_dashboards();
            return true;
        }
        false
    }

    pub(crate) fn dashboards_failure(&mut self, tag: &str, detail: &str) -> bool {
        if let Some(generation) = tag.strip_prefix("dashboards-list:") {
            if generation.parse::<u64>().ok() != Some(self.dashboards.list_generation) {
                return true;
            }
            self.dashboards.list_loading = false;
            self.dashboards.error = detail.to_owned();
            self.changes.push(Change::Dashboards);
            return true;
        }
        if let Some(rest) = tag.strip_prefix("dashboards-detail:") {
            let (generation, _) = rest.split_once(':').unwrap_or((rest, ""));
            if generation.parse::<u64>().ok() != Some(self.dashboards.detail_generation) {
                return true;
            }
            self.dashboards.detail_loading = false;
            self.dashboards.error = detail.to_owned();
            self.changes.push(Change::Dashboards);
            return true;
        }
        if tag.starts_with("dashboards-action:") || tag.starts_with("dashboards-delete:") {
            self.dashboards.action_running = false;
            self.dashboards.error = detail.to_owned();
            self.changes.push(Change::Dashboards);
            return true;
        }
        false
    }

    pub(crate) fn dashboards_sse(&mut self, signal: &SseSignal) {
        if !self.active_sse_event_kinds().contains("dashboard-updated") {
            return;
        }
        match signal {
            SseSignal::Connected(true) => {
                if self.dashboards.endpoint_host != self.base_url {
                    let host = self.base_url.clone();
                    self.dashboards.reset_for_host(&host);
                    self.changes.push(Change::Dashboards);
                } else if self.dashboards.loaded && !self.dashboards.list_loading {
                    self.load_dashboards();
                }
            }
            SseSignal::Event(event) => {
                let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "dashboards-updated" | "dashboard-updated")
                    && self.dashboards.loaded
                    && !self.dashboards.list_loading
                {
                    let target = event
                        .get("id")
                        .or_else(|| event.get("dashboard_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !target.is_empty() && target == self.dashboards.selected_id {
                        self.select_dashboard(target);
                    } else {
                        self.load_dashboards();
                    }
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
    fn dashboards_list_auto_selects_and_hydrates_detail_and_actions() {
        let mut engine = test_engine();
        engine.dashboards.list_generation = 1;
        let list_reply = json!({
            "dir": "/data/dashboards",
            "dashboards": [
                {"id": "fleet-health", "title": "Fleet Health", "kind": "native", "order": 10},
                {"id": "focus-timer", "title": "Focus Timer", "kind": "html", "order": 20}
            ]
        });
        assert!(engine.dashboards_json("dashboards-list:1", list_reply.as_object().unwrap()));
        assert_eq!(engine.dashboards().len(), 2);
        assert_eq!(engine.selected_dashboard_id(), "fleet-health");
        assert!(engine.dashboard_detail_loading());

        let detail_gen = engine.dashboards.detail_generation;
        let detail_reply = json!({
            "id": "fleet-health",
            "title": "Fleet Health",
            "kind": "native",
            "spec": {
                "header": {"title": "Fleet Health", "badge": "OK", "badge_tone": "good"},
                "sections": [{"title": "Metrics", "blocks": [{"type": "metrics", "items": [{"label": "CPU", "value": "12%"}]}]}]
            }
        });
        assert!(engine.dashboards_json(
            &format!("dashboards-detail:{detail_gen}:fleet-health"),
            detail_reply.as_object().unwrap()
        ));
        assert!(!engine.dashboard_detail_loading());
        assert_eq!(
            engine.active_dashboard().map(|d| d.summary.title.as_str()),
            Some("Fleet Health")
        );

        let action_reply = json!({
            "ok": true,
            "action": "check",
            "message": "Checked OK",
            "refresh": false
        });
        assert!(engine.dashboards_json(
            "dashboards-action:fleet-health",
            action_reply.as_object().unwrap()
        ));
        assert_eq!(engine.dashboards_toast(), "Checked OK");
    }
}
