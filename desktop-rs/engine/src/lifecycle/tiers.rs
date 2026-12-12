//! The Host filters its catalog using the effective organization policy.
//! Never substitute offline personal defaults for a missing managed catalog.
use clarp_core::catalog::{self, GATEWAY, Tier, selected_tier, tier_label};
use clarp_core::protocol::Agent;
use clarp_core::tr;
use serde_json::{Value, json};

use crate::Engine;

impl Engine {
    pub fn session_tiers(&self, session: &str) -> &[Tier] {
        on_peer!(self.peer_ref(session), |engine, local| engine
            .session_tiers(local));
        self.launch
            .tiers
            .as_deref()
            .unwrap_or(&self.host_mode_info().tiers)
    }

    pub fn uses_tiers(&self, session: &str, backend: &str) -> bool {
        if backend == GATEWAY {
            return true;
        }
        on_peer!(self.peer_ref(session), |engine, local| engine.uses_tiers(local, backend));
        self.is_managed_host() && !self.launch.raw_services.iter().any(|option| option["id"] == backend)
    }

    pub fn session_tier_label(&self, agent: &Agent) -> Option<String> {
        self.uses_tiers(&agent.session, &agent.backend).then(|| {
            catalog::session_label(
                self.session_tiers(&agent.session),
                &agent.model,
                &agent.model_label,
            )
        })
    }

    pub fn tier_status(&self, session: &str, line: String) -> String {
        if !line.is_empty()
            && let Some(agent) = self.roster().find(session)
            && self.uses_tiers(session, &agent.backend)
            && let Some(status) = catalog::tier_status(&line, &agent.backend, &agent.model)
        {
            return status;
        }
        line
    }

    pub fn launch_tier_label(&self, model: &str) -> String {
        tier_label(self.session_tiers(""), model, "")
    }

    pub(super) fn read_tier_catalog(&mut self, catalog: &clarp_core::json::Object) {
        let Some(provider) = catalog.get("providers").and_then(|p| p.get(GATEWAY))
            .filter(|v| v.is_object()) else { return };
        self.launch.tiers = provider.get("models").and_then(Value::as_array).map(|rows| {
            let mut tiers = catalog::tiers(rows);
            let default = provider["default_model"].as_str();
            for tier in &mut tiers {
                let profile = self.host_mode_info().tiers.iter().find(|p| p.id == tier.id);
                if tier.label.is_empty() && let Some(profile) = profile {
                    tier.label = profile.label.clone();
                }
                tier.default = default.map_or_else(
                    || tier.default || profile.is_some_and(|p| p.default),
                    |id| id == tier.id,
                );
            }
            tiers
        });
        // The effective policy gates services on the Host. Only take those
        // included alongside its managed provider in this same response.
        self.launch.raw_services = catalog::visible_services(catalog, false).into_iter()
            .filter(|v| v["id"] != GATEWAY)
            .filter(|v| v["id"] != catalog::ANTIGRAVITY_ACP || self.antigravity_acp_offered())
            .collect();
    }

    pub(super) fn managed_options(&self) -> Vec<Value> {
        // i18n: New chat, entry for the organization’s tier picker.
        let mut options = vec![json!({"id":GATEWAY, "label":tr!("Tier")})];
        options.extend(self.launch.raw_services.iter().cloned());
        options
    }

    pub(super) fn with_llm(&self, mut body: Value, model: &str, effort: &str) -> Value {
        if body["backend"] == GATEWAY {
            if let Some(tier) = selected_tier(self.session_tiers(""), model) {
                body["model"] = json!(tier.id);
                if tier.efforts.iter().any(|id| id == effort) {
                    body["effort"] = json!(effort);
                }
            }
        } else {
            if !model.trim().is_empty() {
                body["model"] = json!(model.trim());
            }
            if !effort.trim().is_empty() {
                body["effort"] = json!(effort.trim());
            }
        }
        body
    }

    pub fn tier_effort(&self, session: &str, model: &str, effort: &str) -> String {
        selected_tier(self.session_tiers(session), model)
            .and_then(|tier| tier.efforts.iter().find(|id| *id == effort))
            .cloned()
            .unwrap_or_default()
    }
}
