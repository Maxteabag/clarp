//! The runs of a janitor's scheduled task.
//!
//! A janitor whose job is a scheduled task runs when its schedule says: one run for each
//! time that comes due, and each run a turn in the janitor's own conversation. Nothing
//! here starts a turn. The Host looks at each trigger every few seconds ([`Book::look`]),
//! with how the turn of the run that is out ended, if it has; the book answers what is to
//! be handed to the Host's own queue, and is told whether the queue took it
//! ([`Book::handed`]). In between it keeps, for every trigger, what the runner knows
//! ([`Progress`]): when the task runs next, the run that is out, whether its turn was
//! taken, and how long the task waits now.
//!
//! A run that is out belongs to the configuration it was made for. A change of that
//! configuration (a pause, a save, a removal) cuts it off: it may not say anything any
//! more, and its turn may not start.
//!
//! The rules are the Python Host's (`server/lib/janitor_runner.py`, `_scheduled_tick`, and
//! the runs of `server/lib/janitors.py`), held to that runner itself, look by look, by
//! `tests/fixtures/janitor-run-vectors.json` (`server-rs/tools/janitor-run-vectors.py`).
//! In one thing this Host does otherwise, see [`Book::look`]: a task that keeps its pace
//! runs at every time its schedule names.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::adaptive::{self, State};
use super::book::{Book, Config, Trigger, World, agent_of, refused};
use super::{Refused, option_values, turn_templates};
use crate::python;

/// How long after the Host's queue did not take a run it is offered again, and how long a
#[path = "runs_types.rs"]
mod types;
pub use types::*;
pub(in crate::janitors) use types::{
    CANCELLED, COMPLETED, CUT_OFF, ERROR, ERROR_MOST, FAILED, GIVEN_UP, NO_RECEIPTS, NO_RUN,
    OTHER_MODEL, OTHER_OPTIONS, QUEUED, RUN_MISSING, RUN_OVER, RUNNING, TASK_FAILED,
    activity_values,
};

impl Book {
    /// The run of a janitor that is out, if one is. A janitor has one at most.
    pub fn out_of(&self, agent_id: &str) -> Option<&Run> {
        let mut own = self.runs.values().filter(|run| run.agent_id == agent_id);
        own.find(|run| run.out())
    }

    /// The job a trigger belongs to, when the trigger may act: it is on and was not taken
    /// away, its janitor is on, in the generation asked for (any, where none is asked
    /// for), and its agent is a janitor that was not put away.
    fn acting(
        &self,
        attachment_id: &str,
        generation: Option<u64>,
        world: &dyn World,
    ) -> Option<&Config> {
        let trigger = self.triggers.get(attachment_id)?;
        let config = self.configs.get(&trigger.agent_id)?;
        let agent = world.agent(&trigger.agent_id)?;
        let acts = trigger.enabled
            && trigger.retired_at.is_none()
            && config.enabled
            && agent.is_janitor
            && !agent.archived;
        (acts && generation.is_none_or(|asked| asked == config.generation)).then_some(config)
    }

    /// The triggers the runner looks at: those that may act, of janitors whose job is a
    /// scheduled task, in the order they were made (those made together, by their ids).
    pub fn scheduled(&self, world: &dyn World) -> Vec<String> {
        let ours = self.triggers.iter().filter(|(id, _)| {
            let job = self.acting(id, None, world);
            job.is_some_and(|config| config.template_id == SCHEDULED_TASK)
        });
        let mut ours: Vec<(i64, &String)> = ours.map(|(id, kept)| (kept.created_at, id)).collect();
        ours.sort();
        ours.into_iter().map(|(_, id)| id.clone()).collect()
    }

    /// The run that is out for a trigger, as the runner keeps it.
    pub fn out_for(&self, attachment_id: &str) -> Option<&Run> {
        let out = self.progress.get(attachment_id)?.active_run_id.as_ref()?;
        self.runs.get(out).filter(|run| run.out())
    }

    /// Keeps what the runner knows of a trigger, and says on the trigger when it runs next.
    fn keep(&mut self, attachment_id: &str, state: Progress) {
        if let Some(trigger) = self.triggers.get_mut(attachment_id) {
            trigger.next_run_at = state.next_run_at;
        }
        self.progress.insert(attachment_id.to_string(), state);
    }

    /// One look at one trigger of a scheduled task. `ended`: how the turn of the run that
    /// is out ended, if it has. Answers the run to hand to the Host's queue, if there is
    /// one to hand over now; the Host says what the queue answered with [`Book::handed`].
    ///
    /// A time that is due and has no run gets one: one run for the time, never one for
    /// each time that was missed. A run that is out is offered until the queue takes it,
    /// and ends when its turn has: `completed`, or `error` with why. A run whose turn
    /// never ends is given up after two hours. When the run of a time is over, what it
    /// said of itself sets how long the task waits ([`adaptive`]), and from that when it
    /// runs next.
    ///
    /// **Where this Host does otherwise.** The Python Host asks, always, for the first
    /// time of the schedule that is at least the wait after the time that ran, and takes
    /// as the wait of a task that keeps its pace the gap between the two runs that
    /// followed its first. Where the schedule's times are not evenly apart, that gap is
    /// longer than the one that follows, and times are passed over: a task of working
    /// days whose first run was a Thursday runs on Mondays and Thursdays only, a daily
    /// one first run two days before the clocks are put back runs every other day, and
    /// every daily one loses the day the clocks are put forward (`docs/reference-defects.md`,
    /// R31). Here a task that keeps its pace runs at the next time its schedule names;
    /// only a wait that idle runs have stretched is counted from the time that ran.
    pub fn look(
        &mut self,
        attachment_id: &str,
        ended: Option<&Ended>,
        world: &dyn World,
        now_ms: i64,
    ) -> Option<Handed> {
        let config = self.acting(attachment_id, None, world)?.clone();
        if config.template_id != SCHEDULED_TASK {
            return None;
        }
        let trigger = self.triggers.get(attachment_id)?.clone();
        let said = |key: &str| trigger.config.get(key).and_then(Value::as_str);
        let (cron, zone) = (said("cron")?, said("timezone")?);
        // What was kept for another generation of the job is void: the task starts anew.
        let kept = self.progress.get(attachment_id);
        let kept = kept.filter(|state| state.generation == config.generation);
        let mut state = kept.cloned().unwrap_or_else(|| Progress {
            generation: config.generation,
            next_run_at: world.next_run(cron, zone, now_ms),
            ..Progress::default()
        });
        if let Some(out) = state.active_run_id.clone() {
            let Some(run) = self.runs.get(&out).cloned() else {
                state.last_error = Some(RUN_MISSING.to_string());
                self.keep(attachment_id, state);
                return None;
            };
            if run.out() {
                let given_up = now_ms - run.created_at >= GIVEN_UP_AFTER_MS;
                let given_up = given_up.then(|| Ended {
                    failed: true,
                    why: GIVEN_UP.to_string(),
                });
                let Some(ended) = ended.cloned().or(given_up) else {
                    self.keep(attachment_id, state.clone());
                    return self.offer(&state, &run, world, now_ms);
                };
                let (outcome, why) = if ended.failed {
                    let why = if ended.why.is_empty() {
                        TASK_FAILED
                    } else {
                        &ended.why
                    };
                    (ERROR, redact(why))
                } else {
                    (COMPLETED, String::new())
                };
                // A run that may not end any more (its configuration is another) stays
                // as it is, and this look changes nothing.
                self.finish(&run.run_id, outcome, &why, world, now_ms)
                    .ok()?;
            }
            state.active_run_id = None;
            state.delivery_accepted = None;
            if let Some(occurrence) = state.occurrence.as_mut()
                && run.status != CANCELLED
            {
                let over = self.runs.get(&run.run_id).unwrap_or(&run);
                let (activity, summary, _) = adaptive::outcome(
                    &over.status,
                    &over.outcome,
                    &over.activity,
                    &over.activity_summary,
                    &over.error,
                );
                occurrence.activities.push(activity.to_string());
                if !summary.is_empty() {
                    occurrence.summary = summary;
                }
            }
            self.close(&config, &mut state, (cron, zone), world, now_ms);
            self.keep(attachment_id, state);
            return None;
        }
        let due = state.next_run_at.filter(|due| now_ms >= *due);
        let free = self.out_of(&trigger.agent_id).is_none();
        let Some(due) = due.filter(|_| free) else {
            self.keep(attachment_id, state);
            return None;
        };
        // One run for this time. When the task runs after it is set when the run is over;
        // until then, the schedule's next time stands in.
        state.next_run_at = world.next_run(cron, zone, now_ms);
        let occurrence = state.occurrence.get_or_insert_with(|| Occurrence {
            at: due,
            ..Occurrence::default()
        });
        occurrence.runs = 1;
        let id = run_id(attachment_id, config.generation, due);
        state.active_run_id = Some(id.clone());
        state.delivery_accepted = Some(false);
        state.next_delivery_at = Some(now_ms);
        state.last_admitted_at = Some(now_ms);
        let run = self.admit(attachment_id, &trigger, &config, id, world, now_ms)?;
        self.keep(attachment_id, state.clone());
        self.offer(&state, &run, world, now_ms)
    }

    /// Makes the run of a time that is due, as the job stands now. A run of this id that
    /// is there already is that run.
    fn admit(
        &mut self,
        attachment_id: &str,
        trigger: &Trigger,
        config: &Config,
        id: String,
        world: &dyn World,
        now_ms: i64,
    ) -> Option<Run> {
        if let Some(known) = self.runs.get(&id) {
            let same =
                known.attachment_id == attachment_id && known.generation == config.generation;
            return same.then(|| known.clone());
        }
        let agent = world.agent(&trigger.agent_id)?;
        let kept = Value::Object(config.options.clone());
        let options = option_values(&config.template_id, Some(&kept)).ok()?;
        let frozen = json!({
            "template_id": config.template_id, "scope": config.scope,
            "trigger_id": trigger.trigger_id, "trigger_version": trigger.trigger_version,
            "config": trigger.config, "effective_chain": self.model_policy.effective(&agent.session,&agent,config),
            "options": options,
        });
        let run = Run {
            run_id: id.clone(),
            agent_id: trigger.agent_id.clone(),
            session: agent.session,
            attachment_id: attachment_id.to_string(),
            generation: config.generation,
            trace_id: id.clone(),
            status: QUEUED.to_string(),
            configuration: frozen.as_object().cloned().unwrap_or_default(),
            created_at: now_ms,
            ..Run::default()
        };
        self.runs.insert(id, run.clone());
        Some(run)
    }

    /// The run to hand over now, if it is to be: its turn was not taken yet, the time to
    /// offer it again has come, and it may still start.
    fn offer(&self, state: &Progress, run: &Run, world: &dyn World, now_ms: i64) -> Option<Handed> {
        let taken = state.delivery_accepted == Some(true);
        if taken || now_ms < state.next_delivery_at.unwrap_or(0) {
            return None;
        }
        if !self.may_start(&run.session, &run.run_id, &run.trace_id, world) {
            return None;
        }
        Some(Handed {
            run_id: run.run_id.clone(),
            session: run.session.clone(),
            prompt: prompt(run),
        })
    }

    /// What the Host's queue answered when it was handed the run of a trigger. A run that
    /// was not taken is offered again after half a minute: the same run, never another.
    /// Answers whether its turn is taken now.
    pub fn handed(
        &mut self,
        attachment_id: &str,
        how: &Delivery,
        world: &dyn World,
        now_ms: i64,
    ) -> bool {
        let Some(mut state) = self.progress.get(attachment_id).cloned() else {
            return false;
        };
        if self
            .acting(attachment_id, Some(state.generation), world)
            .is_none()
        {
            return false;
        }
        let again = now_ms + OFFERED_AGAIN_AFTER_MS;
        match how {
            Delivery::Taken => {
                state.delivery_accepted = Some(true);
                state.last_delivery_error = Some(String::new());
            }
            Delivery::NotTaken => {
                state.next_delivery_at = Some(again);
                state.last_delivery_error = Some("Dispatch not accepted".to_string());
            }
            Delivery::Broke(what) => {
                state.next_delivery_at = Some(again);
                state.last_delivery_error = Some(what.clone());
            }
        }
        let taken = state.delivery_accepted == Some(true);
        self.keep(attachment_id, state);
        taken
    }

    /// The time a schedule came due is over: what its run said of itself sets how long
    /// the task waits, and from that when it runs next.
    fn close(
        &self,
        config: &Config,
        state: &mut Progress,
        (cron, zone): (&str, &str),
        world: &dyn World,
        now_ms: i64,
    ) {
        let Some(occurrence) = state.occurrence.clone() else {
            return;
        };
        if !state.pending.is_empty() || state.active_run_id.is_some() {
            return;
        }
        let ended_as = |word: &str| occurrence.activities.iter().any(|one| one == word);
        let activity = if ended_as(adaptive::WORKED) {
            adaptive::WORKED
        } else if ended_as(adaptive::FAILED) {
            adaptive::FAILED
        } else {
            adaptive::IDLE
        };
        let summary = match (
            occurrence.summary.is_empty(),
            occurrence.activities.is_empty(),
        ) {
            (false, _) => occurrence.summary.as_str(),
            (true, true) => "Nothing to review",
            (true, false) => "",
        };
        let measured = state.cron_base_seconds.filter(|base| *base != 0);
        let base = measured.unwrap_or_else(|| world.base_interval(cron, zone, now_ms));
        state.cron_base_seconds = Some(base);
        let kept = Value::Object(config.options.clone());
        let options = option_values(&config.template_id, Some(&kept)).unwrap_or_default();
        let longest = options.get("max_interval_seconds").and_then(Value::as_i64);
        let waited = state.adaptive.get_or_insert_with(State::default);
        let set = (base, longest);
        let interval = adaptive::advance(waited, activity, summary, set, Some(now_ms));
        let (pace, _) = adaptive::bounds(base, longest);
        let interval = interval.unwrap_or(pace);
        state.occurrence = None;
        // A task that keeps its pace runs at the next time its schedule names. Only a wait
        // that was stretched is counted from the time that ran.
        let earliest = if interval > pace {
            now_ms.max(occurrence.at + interval * 1000 - 1)
        } else {
            now_ms.max(occurrence.at)
        };
        state.next_run_at = world.next_run(cron, zone, earliest);
    }

    /// A run that is out and may still act: the trigger and the job it was made for are
    /// as they were. Otherwise why not, in the Python Host's words.
    pub(super) fn acting_run(&self, run_id: &str, world: &dyn World) -> Result<&Run, Refused> {
        let run = self.runs.get(run_id);
        let run = run.ok_or_else(|| refused(404, "run_not_found", NO_RUN))?;
        if !run.out() {
            return Err(refused(409, "run_terminal", RUN_OVER));
        }
        let stale = |why: &str| refused(409, "stale_generation", why);
        let config = self.acting(&run.attachment_id, Some(run.generation), world);
        let config = config.ok_or_else(|| stale(CUT_OFF))?;
        let agent = agent_of(&run.agent_id, world)?;
        let frozen = run.configuration.get("effective_chain");
        let frozen =
            frozen.filter(|chain| chain.as_object().is_some_and(|chain| !chain.is_empty()));
        if frozen.is_some_and(|frozen| {
            *frozen != self.model_policy.effective(&agent.session, &agent, config)
        }) {
            return Err(stale(OTHER_MODEL));
        }
        let kept = Value::Object(config.options.clone());
        let options = option_values(&config.template_id, Some(&kept))?;
        let empty = Map::new();
        let frozen = run.configuration.get("options").and_then(Value::as_object);
        if *frozen.unwrap_or(&empty) != options {
            return Err(stale(OTHER_OPTIONS));
        }
        Ok(run)
    }

    /// Whether the turn of a run may start: asked by the Host when the turn is taken from
    /// its queue, and once more when it starts.
    pub fn may_start(
        &self,
        session: &str,
        run_id: &str,
        trace_id: &str,
        world: &dyn World,
    ) -> bool {
        let Ok(run) = self.acting_run(run_id, world) else {
            return false;
        };
        let job = run.configuration.get("template_id").and_then(Value::as_str);
        let a_turn = job.is_some_and(|job| turn_templates().iter().any(|one| one == job));
        run.session == session && run.trace_id == trace_id && a_turn
    }

    /// What a run says of itself before it ends: `worked`, `idle` or `failed`, and one
    /// line. Said again, the later word holds.
    pub fn report(
        &mut self,
        run_id: &str,
        activity: &str,
        summary: &str,
        world: &dyn World,
    ) -> Result<Value, Refused> {
        let (activity, summary) = activity_values(activity, summary)?;
        self.acting_run(run_id, world)?;
        if let Some(run) = self.runs.get_mut(run_id) {
            run.activity.clone_from(&activity);
            run.activity_summary.clone_from(&summary);
        }
        Ok(json!({ "run_id": run_id, "activity": activity, "summary": summary }))
    }

    /// What a run is given to read when its turn begins.
    pub fn context(&self, run_id: &str, world: &dyn World) -> Result<Value, Refused> {
        let run = self.acting_run(run_id, world)?;
        Ok(json!({ "run_id": run_id, "generation": run.generation, "candidates": [] }))
    }

    /// The turn of a run has started.
    pub fn started(
        &mut self,
        run_id: &str,
        world: &dyn World,
        now_ms: i64,
    ) -> Result<Value, Refused> {
        self.acting_run(run_id, world)?;
        let run = self.runs.get_mut(run_id);
        let run = run.ok_or_else(|| refused(404, "run_not_found", NO_RUN))?;
        run.status = RUNNING.to_string();
        run.started_at.get_or_insert(now_ms);
        Ok(run.shown())
    }

    /// Ends a run that is out: `completed`, or `error` with why. One that is over stays as
    /// it is.
    fn finish(
        &mut self,
        run_id: &str,
        outcome: &str,
        why: &str,
        world: &dyn World,
        now_ms: i64,
    ) -> Result<(), Refused> {
        let run = self.runs.get(run_id);
        let run = run.ok_or_else(|| refused(404, "run_not_found", NO_RUN))?;
        if !run.out() {
            return Ok(());
        }
        let agent_id = self.acting_run(run_id, world)?.agent_id.clone();
        let why = python::first(why, ERROR_MOST);
        let why = if why.is_empty() && outcome == ERROR {
            NO_RECEIPTS
        } else {
            why
        };
        let status = match outcome {
            ERROR => FAILED,
            CANCELLED => CANCELLED,
            _ => COMPLETED,
        };
        if let Some(run) = self.runs.get_mut(run_id) {
            run.status = status.to_string();
            run.outcome = outcome.to_string();
            run.finished_at = Some(now_ms);
            run.error = why.to_string();
        }
        if let Some(config) = self.configs.get_mut(&agent_id) {
            config.last_run_at = Some(now_ms);
            config.last_error = why.to_string();
            config.updated_at = now_ms;
        }
        self.forget_old(&agent_id);
        Ok(())
    }

    /// The runs of a janitor, the newest first.
    fn newest_first(&self, agent_id: &str) -> Vec<&Run> {
        let own = self.runs.values().filter(|run| run.agent_id == agent_id);
        let mut own: Vec<&Run> = own.collect();
        own.sort_by(|one, other| {
            let (one, other) = (
                (one.created_at, &one.run_id),
                (other.created_at, &other.run_id),
            );
            other.cmp(&one)
        });
        own
    }

    /// Of the runs of a janitor that are over, the newest hundred are kept.
    pub(super) fn forget_old(&mut self, agent_id: &str) {
        let over = self.newest_first(agent_id).into_iter();
        let over = over.filter(|run| !run.out()).skip(RUNS_MOST);
        let old: Vec<String> = over.map(|run| run.run_id.clone()).collect();
        for run_id in old {
            self.runs.remove(&run_id);
        }
    }

    /// The runs of a janitor as an app reads them: the newest first, `limit` at most (one
    /// at least, a hundred at most).
    pub fn runs_of(&self, key: &str, limit: i64, world: &dyn World) -> Result<Vec<Value>, Refused> {
        let agent = agent_of(key, world)?;
        let most = usize::try_from(limit.clamp(1, 100)).unwrap_or(1);
        let own = self.newest_first(&agent.agent_id).into_iter();
        Ok(own.take(most).map(Run::shown).collect())
    }
}
