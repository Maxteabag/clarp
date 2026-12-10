use serde_json::{Map, Value, json};

use super::super::adaptive::{self, State};
use super::super::{Refused, option_patch, option_values, portrait, supported_triggers, template};

use super::*;

impl Book {
    /// Removes a janitor: it is paused, what was started for it may not act any more, and
    /// its agent is put away. Its conversation and what it did stay.
    pub fn remove(
        &mut self,
        key: &str,
        expected_revision: &Value,
        world: &dyn World,
        now_ms: i64,
    ) -> Result<Vec<Effect>, Refused> {
        let agent = agent_of(key, world)?;
        let id = agent.agent_id;
        if expected_revision.as_u64() != Some(self.config(&id)?.revision) {
            return Err(conflict());
        }
        if self.builtins.contains_key(&id) {
            let why = "Pause a built-in Janitor instead of removing it";
            return Err(refused(409, "builtin_janitor", why));
        }
        self.fence(&id, now_ms);
        if let Some(kept) = self.moved(&id, now_ms) {
            kept.enabled = false;
        }
        Ok(vec![Effect::PutAway { agent_id: id }])
    }

    /// Lets a janitor go: it is an agent like any other again, and what it was as a janitor
    /// stays kept, paused, for the day it is made one again. It has to be paused and at
    /// rest. One of the Host's own is not let go. Handing what it kept to a successor
    /// (`successor`) is for a job this Host does not run yet.
    pub fn release(
        &mut self,
        key: &str,
        expected_revision: &Value,
        successor: (Option<&Value>, Option<&Value>),
        world: &dyn World,
        now_ms: i64,
    ) -> Result<Vec<Effect>, Refused> {
        let named = |said: Option<&Value>| said.is_some_and(|said| !said.is_null());
        if named(successor.0) != named(successor.1) {
            let why = "A maintenance successor needs its session and current revision";
            return Err(Refused::new(400, "invalid_janitor", why));
        }
        let agent = agent_of(key, world)?;
        let id = agent.agent_id.clone();
        let config = self.config(&id)?.clone();
        if expected_revision.as_u64() != Some(config.revision) {
            return Err(conflict());
        }
        if self.builtins.contains_key(&id) {
            let why = "A built-in Janitor cannot be released";
            return Err(refused(409, "builtin_janitor", why));
        }
        if config.enabled {
            let why = "Pause this Janitor before releasing or handing off maintenance";
            return Err(refused(409, "janitor_enabled", why));
        }
        if agent.busy {
            let why = "Wait for current maintenance and cancellation to finish";
            return Err(refused(409, "agent_busy", why));
        }
        if !agent.is_janitor {
            if named(successor.0) {
                let why = "This Janitor was already released";
                return Err(refused(409, "janitor_released", why));
            }
            return Ok(Vec::new());
        }
        if named(successor.0) {
            // What a janitor kept for the agents it watched (their labels) is handed to
            // another: nothing is kept for them here yet.
            let why = "Handing a janitor's work to a successor is not built on this Host yet";
            return Err(refused(501, "not_built", why));
        }
        self.fence(&id, now_ms);
        self.moved(&id, now_ms);
        Ok(vec![Effect::Release { agent_id: id }])
    }

    /// Puts a janitor's tuning back as its job has it: its triggers' settings (those its job
    /// is installed with, else the trigger's own), how it is run (as its job is installed,
    /// where its tool can run it so), its options, and the model its job recommends where it
    /// runs on the tool its job recommends. Who it is, what it watches and what it did stay.
    pub fn reset_defaults(
        &mut self,
        key: &str,
        expected_revision: &Value,
        world: &mut dyn World,
        now_ms: i64,
    ) -> Result<Vec<Effect>, Refused> {
        let agent = agent_of(key, world)?;
        let config = self.config(&agent.agent_id)?.clone();
        let job = template(&config.template_id)?;
        let seeds = job["seed_attachments"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut attachments = Vec::new();
        for (id, kept) in self.triggers_of(&agent.agent_id) {
            let seed = seeds
                .iter()
                .rev()
                .find(|seed| seed["trigger_id"] == kept.trigger_id);
            let defaults = super::super::triggers().iter().find(|trigger| {
                trigger["trigger_id"] == kept.trigger_id
                    && trigger["version"] == kept.trigger_version
            });
            let config = match seed {
                Some(seed) => seed["config"].clone(),
                None => defaults.map_or(json!({}), |trigger| trigger["defaults"].clone()),
            };
            attachments.push(json!({
                "attachment_id": id, "trigger_id": kept.trigger_id,
                "trigger_version": kept.trigger_version, "enabled": kept.enabled,
                "config": config,
            }));
        }
        // A tool that cannot shut a run off keeps the plain way of running it.
        let seeded = job["seed_execution"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let shut_off = seeded.get("isolated").is_some_and(crate::python::truthy);
        let execution = if shut_off && !super::super::isolates(&agent.backend) {
            Map::new()
        } else {
            seeded
        };
        let mut options = Map::new();
        for option in job["options"].as_array().map_or(&[][..], Vec::as_slice) {
            if let Some(key) = option["key"].as_str() {
                options.insert(key.to_string(), option["default"].clone());
            }
        }
        let recommended = job["recommended_backend"] == json!(agent.backend);
        let model = recommended
            .then(|| job["recommended_model"].clone())
            .filter(|model| model.as_str().is_some_and(|name| !name.is_empty()));
        let mut asked = Asked::new();
        asked.insert("attachments".to_string(), json!(attachments));
        asked.insert("execution".to_string(), Value::Object(execution));
        asked.insert("options".to_string(), Value::Object(options));
        if let Some(model) = model {
            asked.insert("model".to_string(), model);
            asked.insert("effort".to_string(), job["recommended_effort"].clone());
        }
        self.configure(key, expected_revision, &asked, world, now_ms)
    }

    /// Takes over, once, the choice a device made of how tools are explained before the
    /// janitor that explains them had options. A choice that is made already stands.
    pub fn adopt_options(
        &mut self,
        key: &str,
        expected_revision: &Value,
        options: &Value,
        world: &dyn World,
        now_ms: i64,
    ) -> Result<(), Refused> {
        let only = options
            .as_object()
            .filter(|given| given.len() == 1 && given.contains_key("detail_level"));
        let Some(given) = only else {
            let why = "Only the legacy detail_level option may be adopted";
            return Err(Refused::new(400, "invalid_janitor", why));
        };
        option_patch("tool-explainer", options, None)?;
        let agent = agent_of(key, world)?;
        let id = &agent.agent_id;
        let config = self.config(id)?.clone();
        let explains = self
            .builtins
            .get(id)
            .is_some_and(|role| role == "tool-explainer")
            && agent.is_janitor
            && !agent.archived
            && config.template_id == "tool-explainer";
        if !explains {
            let why = "Legacy options can only be adopted by the built-in tool explainer";
            return Err(refused(409, "invalid_adoption", why));
        }
        if config.options.contains_key("detail_level") {
            return Ok(());
        }
        if expected_revision.as_u64() != Some(config.revision) {
            return Err(conflict());
        }
        let options = option_patch(
            "tool-explainer",
            &Value::Object(given.clone()),
            Some(&config.options),
        )?;
        self.fence(id, now_ms);
        if let Some(kept) = self.moved(id, now_ms) {
            kept.options = options;
        }
        Ok(())
    }

    /// The janitors of the Host: the agents that are janitors, have a job and were not put
    /// away, by their ids.
    pub fn listed(&self, world: &dyn World) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in self.configs.keys() {
            if world
                .agent(id)
                .is_some_and(|agent| agent.is_janitor && !agent.archived)
            {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// A janitor as an app reads it.
    pub fn shown(&self, key: &str, world: &dyn World, now_ms: i64) -> Result<Value, Refused> {
        let agent = agent_of(key, world)?;
        let id = &agent.agent_id;
        let config = self.config(id)?;
        let role = self.builtins.get(id);
        let job = template(&config.template_id)?;
        let kept = Value::Object(config.options.clone());
        let options = option_values(&config.template_id, Some(&kept))?;
        let mut chosen: Vec<&String> = config.options.keys().collect();
        chosen.sort();
        let own = role.is_none();
        let face = if agent.is_janitor {
            world.face(portrait(&config.template_id))
        } else {
            String::new()
        };
        let current = self.out_of(id).map(|run| run.run_id.clone());
        let health = match (config.enabled, &current, config.last_error.is_empty()) {
            (false, _, _) => "paused",
            (true, Some(_), _) => "running",
            (true, None, false) => "needs_attention",
            (true, None, true) => "ready",
        };
        let attachments: Vec<Value> = self
            .triggers_of(id)
            .into_iter()
            .map(|(attachment_id, kept)| {
                json!({
                    "attachment_id": attachment_id, "trigger_id": kept.trigger_id,
                    "trigger_version": kept.trigger_version, "enabled": kept.enabled,
                    "config": kept.config, "next_run_at": kept.next_run_at,
                })
            })
            .collect();
        Ok(json!({
            "agent_id": id, "session": agent.session, "name": agent.name,
            "is_janitor": agent.is_janitor, "enabled": config.enabled,
            "revision": config.revision, "builtin_role": role,
            "execution": config.execution, "options": options,
            "configured_option_keys": chosen, "avatar_url": face,
            "capabilities": { "can_change_template": own, "can_remove": own, "can_release": own },
            "supported_trigger_ids": supported_triggers(job),
            "cancellation_pending": !config.enabled
                && (agent.busy || self.pending_claim(id, now_ms)),
            "generation": config.generation, "template_id": config.template_id,
            "model": agent.model, "effort": agent.effort, "backend": agent.backend,
            "scope": config.scope, "health": health, "last_error": config.last_error,
            "last_run_at": config.last_run_at, "last_change_at": config.last_change_at,
            "current_run_id": current, "attachments": attachments,
            "cadence": self.cadence(id, config, &options, world, now_ms),
        }))
    }

    /// For each thing a janitor does at intervals: how long it waits between two runs as it
    /// is set, as it is now, and at the longest, and when it runs next.
    fn cadence(
        &self,
        agent_id: &str,
        config: &Config,
        options: &Map<String, Value>,
        world: &dyn World,
        now_ms: i64,
    ) -> Vec<Value> {
        let longest = options.get("max_interval_seconds").and_then(Value::as_i64);
        let fresh = State::default();
        // The janitors the Host runs by itself wait as their options say.
        let own = |lane: &str, option: &str| {
            let base = options.get(option).and_then(Value::as_i64).unwrap_or(0);
            let provider = lane.strip_prefix("hotseat-switcher.");
            let progress = provider
                .and_then(|tool| {
                    self.progress
                        .get(&format!("account-switch/{agent_id}/{tool}"))
                })
                .filter(|p| p.generation == config.generation);
            adaptive::cadence(
                progress.and_then(|p| p.adaptive.as_ref()).unwrap_or(&fresh),
                (base, longest),
                progress
                    .and_then(|p| p.next_run_at)
                    .filter(|_| config.enabled),
                lane,
            )
        };
        match config.template_id.as_str() {
            "label-auditor" => return vec![own("label-auditor", "interval_seconds")],
            "quota-monitor" => return vec![own("quota-keeper", "interval_seconds")],
            "account-hotseat" => {
                return vec![
                    own("hotseat-switcher.claude", "interval_seconds"),
                    own("hotseat-switcher.codex", "codex_interval_seconds"),
                ];
            }
            _ => {}
        }
        let mut lanes = Vec::new();
        for (id, kept) in self.triggers_of(agent_id) {
            // What the runner kept of the trigger, where it was kept for the job as it is.
            let state = self.progress.get(id);
            let state = state.filter(|state| state.generation == config.generation);
            let base = match kept.trigger_id.as_str() {
                "active-interval" => kept.config.get("interval_seconds").and_then(Value::as_i64),
                "schedule" => {
                    let measured = state.and_then(|state| state.cron_base_seconds);
                    let said = |key: &str| kept.config.get(key).and_then(Value::as_str);
                    measured.filter(|base| *base != 0).or_else(|| {
                        let (expression, zone) = (said("cron")?, said("timezone")?);
                        Some(world.base_interval(expression, zone, now_ms))
                    })
                }
                _ => continue,
            };
            let waited = state.and_then(|state| state.adaptive.as_ref());
            let next = kept.next_run_at.filter(|_| config.enabled);
            let lane = format!("{}:{id}", kept.trigger_id);
            let set = (base.unwrap_or(900), longest);
            lanes.push(adaptive::cadence(
                waited.unwrap_or(&fresh),
                set,
                next,
                &lane,
            ));
        }
        lanes
    }
}

/// Whether two scopes, as they are kept, have an agent in common.
pub(super) fn overlap(ours: &Map<String, Value>, theirs: &Map<String, Value>) -> bool {
    let side = |scope: &Map<String, Value>, key: &str| -> Vec<String> {
        let ids = scope.get(key).and_then(Value::as_array);
        let ids = ids.map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
        ids.unwrap_or_default()
    };
    let as_scope = |scope: &Map<String, Value>| super::super::Scope {
        agent_ids: side(scope, "agent_ids"),
        exclude_agent_ids: side(scope, "exclude_agent_ids"),
    };
    as_scope(ours).overlaps(&as_scope(theirs))
}
