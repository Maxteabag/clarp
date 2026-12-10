//! When the owner of a goal is woken for it.
//!
//! A goal whose owner asked to be woken for it (it is "enrolled") says in its continuation
//! how the work goes on: at a time, when a background job ends, or not until someone
//! unblocks it. Whoever holds the agent looks at its goals whenever something changed and
//! when the next one is due, and wakes the owner with a message when a goal is due and the
//! owner rests. A wake that is not followed by a checkpoint is tried again, later each time,
//! and after the goal's limit of tries a person has to look.
//!
//! The rules are those of the Python Host's `server/lib/task_goal_recovery.py`, and the
//! message is word for word the one it sends. What that file needs leases and receipts for
//! is not here: on this Host a goal and its owner's mailbox belong to one agent and are
//! written by one thread in one append, so a wake is sent and recorded, or neither.

use serde_json::{Map, Value, json};

use super::{Change, Goal, GoalBook, Plan, World, generation, plain, remember, set, truthy};
use crate::jobs::{Job, parse_handle};
use crate::python::dumps as python_json;

/// What the id of a wake begins with: of the message it is sent as, and of its trace.
pub const WAKE_PREFIX: &str = "task-goal-";
/// Failures that say nothing about the goal: no account had usage left. They do not use up
/// the goal's tries.
const CAPACITY_CODES: [&str; 1] = ["usage_limit"];
/// A goal none of whose wakes has completed for this long goes to attention whatever the
/// reason. Eight days, because a usage window lasts up to a week.
const WAKE_COMPLETION_CEILING_MS: i64 = 8 * 24 * 3_600_000;
/// The states in which a goal is left alone.
const AT_REST: [&str; 3] = ["blocked", "attention", "not_enrolled"];
const TRUNCATED: &str = " [preview truncated; read the current goal]";

/// Failures only a person can clear, and what that person has to do.
fn person_has_to(code: &str) -> Option<&'static str> {
    match code {
        "auth" => Some("a person has to sign in to the account again"),
        "account_plan" => Some(
            "a person has to switch to an account whose plan includes the model, \
             or choose another model",
        ),
        "billing" => {
            Some("a person has to pay or raise the limit, or pick another model or account")
        }
        _ => None,
    }
}

/// How a turn of the owner ended.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnSeen {
    /// `completed`, `failed` or `interrupted`.
    pub outcome: String,
    /// Its tool was started.
    pub started: bool,
    pub ended_at_ms: i64,
    /// The category of a failure, when it has one: `usage_limit`, `auth` and the like.
    pub code: String,
    /// The failure in words.
    pub message: String,
}

/// What is seen around a goal when it is looked at.
pub struct Seen<'a> {
    pub now_ms: i64,
    /// The name the owner's session has now.
    pub session: &'a str,
    /// The owner's conversation with its tool as it is bound now, or empty.
    pub native_session: &'a str,
    /// Why the owner is not to be woken now, as a code and a sentence. `None`: it rests.
    pub busy: Option<(&'a str, &'a str)>,
    /// The owner's last turn that ended, when none runs.
    pub rested: Option<&'a TurnSeen>,
    /// The owner's background job with this id.
    pub job: &'a dyn Fn(&str) -> Option<&'a Job>,
    /// How the turn of the wake with this id ended, once it has.
    pub wake: &'a dyn Fn(&str) -> Option<TurnSeen>,
    pub token_hex: &'a mut dyn FnMut(usize) -> String,
}

/// What looking at a goal comes to.
#[derive(Debug, Clone, PartialEq)]
pub enum Looked {
    Nothing,
    /// Something about the goal is to be written. Nobody is woken.
    Noted(Change),
    /// The owner is to be woken with this message: it and the change are written together.
    Wake {
        change: Change,
        request_id: String,
        prompt: String,
    },
}

/// A wake that was sent and did not run to its end.
struct Undelivered {
    request_id: String,
    outcome: String,
    started: bool,
    code: String,
    reason: String,
}

fn number(state: &Map<String, Value>, field: &str) -> i64 {
    state.get(field).and_then(Value::as_i64).unwrap_or(0)
}

fn state_of(state: &Map<String, Value>) -> &str {
    state.get("state").and_then(Value::as_str).unwrap_or("")
}

/// A value for a prompt: all of it when it is short, its beginning when it is not.
fn preview(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        format!("{}{TRUNCATED}", super::clip(text, limit))
    }
}

/// A word as a shell takes it for one word: as it is when nothing in it means anything to
/// a shell, in single quotes otherwise.
fn shell_quote(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

/// The hour and minute of a moment. In UTC, and said so: the kernel knows no time zone.
fn hour_and_minute(at_ms: i64) -> String {
    let minutes = at_ms.div_euclid(60_000).rem_euclid(24 * 60);
    format!("{:02}:{:02} UTC", minutes / 60, minutes % 60)
}

/// When the goal is woken next, in words.
fn next_try(state: &Map<String, Value>, now: i64) -> String {
    match number(state, "due_at") {
        due if due <= now => "now".to_string(),
        due => hour_and_minute(due),
    }
}

/// The last wake that did not complete, in words.
fn last_wake(state: &Map<String, Value>) -> String {
    let code = plain(state.get("undelivered_code"));
    let how = if CAPACITY_CODES.contains(&code.as_str()) {
        "found no account with usage"
    } else if truthy(state.get("undelivered_started")) {
        "started and failed"
    } else {
        "did not start"
    };
    format!(
        "the last wake {how} ({})",
        plain(state.get("undelivered_reason"))
    )
}

/// How the wake that was last sent ended without completing, or nothing while it waits,
/// runs, completed, or was already noted.
fn undelivered(state: &Map<String, Value>, seen: &Seen<'_>) -> Option<Undelivered> {
    let request = plain(state.get("request_id"));
    if !matches!(state_of(state), "admitted" | "queued" | "retry")
        || request.is_empty()
        || plain(state.get("undelivered_request_id")) == request
    {
        return None;
    }
    let turn = (seen.wake)(&request).filter(|turn| turn.outcome != "completed")?;
    let code = match turn.code.as_str() {
        "" if turn.started => "failed".to_string(),
        "" => "not_started".to_string(),
        code => code.to_string(),
    };
    let reason = match turn.message.as_str() {
        "" => format!("Its turn {}", turn.outcome),
        message => message.to_string(),
    };
    Some(Undelivered {
        request_id: request,
        outcome: turn.outcome,
        started: turn.started,
        code,
        reason,
    })
}

/// Why the goal's owner may not be woken for it now, or nothing.
fn boundary<'a>(plan: &Plan, goal: &Goal, seen: &Seen<'a>) -> Option<(&'a str, &'a str)> {
    if seen.session != plan.session || goal.text("owner_agent_id") != plan.agent_id {
        return Some((
            "owner_changed",
            "Owner binding changed; explicit re-enrollment required",
        ));
    }
    if seen.native_session.is_empty() || seen.native_session != goal.text("native_session_id") {
        return Some((
            "owner_changed",
            "Native conversation changed; explicit re-enrollment required",
        ));
    }
    seen.busy
}

/// Whether a goal differs from what is stored in more than the stamp of the latest look.
fn changed_beyond_observation(stored: &Goal, goal: &Goal) -> bool {
    let without_stamp = |state: &Map<String, Value>| {
        let mut state = state.clone();
        state.remove("observed_at");
        state.remove("observed_reason");
        state
    };
    stored.fields != goal.fields
        || stored.history != goal.history
        || stored.history_offset != goal.history_offset
        || without_stamp(&stored.continuation) != without_stamp(&goal.continuation)
}

fn noted(mut plan: Plan, goal: Goal, write: bool) -> Looked {
    if !write {
        return Looked::Nothing;
    }
    plan.goal = Some(goal);
    Looked::Noted(Change {
        plan,
        documents: Vec::new(),
    })
}

impl GoalBook {
    /// The goals whose owner is woken for them: enrolled, and being worked.
    pub fn watched(&self) -> impl Iterator<Item = &Plan> {
        self.plans().filter(|plan| {
            plan.status == "active" && plan.recovery_enabled != 0 && plan.goal.is_some()
        })
    }

    /// The earliest moment a watched goal is due, for whoever sets the alarm.
    pub fn next_due(&self) -> Option<i64> {
        self.watched()
            .filter_map(|plan| plan.goal.as_ref())
            .filter(|goal| !AT_REST.contains(&goal.state()))
            .filter_map(|goal| goal.continuation.get("due_at").and_then(Value::as_i64))
            .min()
    }

    /// The message a goal's owner is woken with.
    pub fn wake_prompt(&self, plan_id: &str) -> Option<String> {
        let plan = self.plan(plan_id)?;
        Some(self.prompt(plan, plan.goal.as_ref()?))
    }

    fn prompt(&self, plan: &Plan, goal: &Goal) -> String {
        let field = |from: Option<&Value>, name: &str| plain(from.and_then(|v| v.get(name)));
        let checkpoint = goal.fields.get("checkpoint").filter(|c| c.is_object());
        let at = match checkpoint.and_then(|checkpoint| checkpoint.get("at")) {
            Some(at) => plain(Some(at)),
            None => "none".to_string(),
        };
        let wake = &goal.continuation;
        let result = wake.get("dependency_result").unwrap_or(&Value::Null);
        let documents = self.document_index(&plan.plan_id, &[]);
        let index: Vec<Value> = documents
            .iter()
            .take(8)
            .map(|d| json!([preview(&plain(d.get("name")), 128), d["revision"]]))
            .collect();
        let more = if documents.len() > 8 {
            " [index truncated; read the current goal]"
        } else {
            ""
        };
        format!(
            "Continue your durable outcome commitment. Reassess current conditions and fresh \
             results; choose your own next actions, collaborators and wake timing within the \
             original authority. Earlier next-work text is provisional context, not a fixed \
             script. Answering a side question or ending a turn does not complete this goal. \
             Record a checkpoint with evidence and a continuation or explicit blocker before \
             yielding. Never self-approve pending permissions.\n\n\
             Goal: {plan_id} (plan revision {revision}).\n\
             Before acting, read the authoritative outcome, complete limits, criteria and \
             checkpoint: clarp-goal get {quoted}\n\
             The following previews are provisional context; they do not replace the full \
             goal.\n\
             Outcome: {outcome}\n\
             Limits: {limits}\n\
             Checkpoint at: {at}\n\
             Progress: {progress}\n\
             Provisional next work: {next_work}\n\
             Continuation: {reason}\n\
             Dependency result: {result}\n\
             Working documents (name, revision; retrieve with clarp-goal read): {index}{more}",
            plan_id = plan.plan_id,
            revision = plan.revision,
            quoted = shell_quote(&plan.plan_id),
            outcome = preview(&plain(goal.fields.get("outcome")), 1024),
            limits = preview(&plain(goal.fields.get("limits")), 1024),
            progress = preview(&field(checkpoint, "progress"), 1536),
            next_work = preview(&field(checkpoint, "next_work"), 1536),
            reason = preview(&plain(wake.get("reason")), 512),
            result = preview(&python_json(result), 512),
            index = python_json(&Value::Array(index)),
        )
    }

    /// A Stop holds the agent's goals too: every one that is being worked is paused, for
    /// this reason, until someone resumes it.
    pub fn stopped(&self, reason: &str, world: &mut World<'_>) -> Vec<Change> {
        let active: Vec<(&str, i64)> = self
            .plans()
            .filter(|plan| plan.status == "active" && plan.goal.is_some())
            .map(|plan| (plan.plan_id.as_str(), plan.revision))
            .collect();
        let data = json!({ "reason": reason });
        active
            .into_iter()
            .filter_map(|(plan_id, revision)| {
                self.act(plan_id, revision, "pause", &data, world).ok()
            })
            .collect()
    }

    /// Looks at a goal: notes what happened around it since it was last looked at, and says
    /// whether its owner is to be woken for it now.
    pub fn look(&self, plan_id: &str, seen: &mut Seen<'_>) -> Looked {
        let Some(known) = self.watched().find(|plan| plan.plan_id == plan_id) else {
            return Looked::Nothing;
        };
        let Some(stored) = &known.goal else {
            return Looked::Nothing;
        };
        if AT_REST.contains(&stored.state()) {
            return Looked::Nothing;
        }
        let now = seen.now_ms;
        let mut plan = known.clone();
        let mut goal = stored.clone();
        plan.goal = None;
        let revision = plan.revision;
        let limit = goal
            .fields
            .get("recovery_limit")
            .and_then(Value::as_i64)
            .unwrap_or(5);
        let mut changed = false;

        // What the owner's turn came to, once for each turn that ended after a wake.
        let dispatched = Some(number(&goal.continuation, "last_dispatch_at")).filter(|at| *at != 0);
        if let (Some(dispatched), Some(turn)) = (dispatched, seen.rested)
            && turn.ended_at_ms >= dispatched
            && goal
                .continuation
                .get("execution_observed_at")
                .and_then(Value::as_i64)
                != Some(turn.ended_at_ms)
        {
            let kind = if turn.outcome == "completed" {
                "done"
            } else {
                "interrupted"
            };
            let message = match turn.message.as_str() {
                "" => "Owner turn ended; outcome remains unfinished",
                message => message,
            };
            let execution = json!({ "kind": kind, "reason": turn.code, "message": message });
            set(
                &mut goal.continuation,
                json!({ "last_execution": execution, "execution_observed_at": turn.ended_at_ms }),
            );
            let at = turn.ended_at_ms;
            remember(
                &mut plan,
                &mut goal,
                "execution_observed",
                revision,
                execution,
                at,
            );
            changed = true;
        }

        // A wake that did not run to its end is said once: until then the goal reads as
        // if its owner had been woken.
        if let Some(failed) = undelivered(&goal.continuation, seen) {
            let state = &mut goal.continuation;
            let said = if CAPACITY_CODES.contains(&failed.code.as_str()) {
                // No account had usage: the goal is not at fault, so this try is not one of
                // its tries. It is still tried later each time.
                let failures = number(state, "capacity_failures") + 1;
                state.insert("capacity_failures".to_string(), json!(failures));
                if failed.started {
                    "Wake started and failed: no account with usage".to_string()
                } else {
                    "Wake not delivered: no account with usage".to_string()
                }
            } else {
                let counted = number(state, "attempts") - number(state, "capacity_failures");
                let how = if failed.started {
                    "Wake started and failed: "
                } else {
                    "Wake did not start: "
                };
                format!("{how}{}; attempt {counted} of {limit}", failed.reason)
            };
            // The first failure in a row starts the clock of the ceiling.
            if !state.contains_key("uncompleted_since") {
                state.insert(
                    "uncompleted_since".to_string(),
                    json!(dispatched.unwrap_or(now)),
                );
            }
            let reason = format!("{said}; next try {}", next_try(state, now));
            set(
                state,
                json!({
                    "reason": reason,
                    "undelivered_request_id": failed.request_id,
                    "undelivered_reason": failed.reason,
                    "undelivered_started": failed.started,
                    "undelivered_code": failed.code,
                }),
            );
            let kind = if failed.started {
                "wake_failed"
            } else {
                "wake_undelivered"
            };
            let detail = json!({
                "request_id": failed.request_id, "outcome": failed.outcome,
                "started": failed.started, "code": failed.code, "reason": failed.reason,
            });
            remember(&mut plan, &mut goal, kind, revision, detail, now);
            changed = true;
        }
        // Seen, not inferred: only a wake whose turn completed ends a row of failures.
        if goal.continuation.contains_key("uncompleted_since") {
            let request = plain(goal.continuation.get("request_id"));
            let completed = !request.is_empty()
                && (seen.wake)(&request).is_some_and(|turn| turn.outcome == "completed");
            if completed {
                goal.continuation.remove("uncompleted_since");
                changed = true;
            }
        }

        if let Some((code, reason)) = boundary(known, stored, seen) {
            let state = &mut goal.continuation;
            if state.get("observed_state").and_then(Value::as_str) != Some(code) {
                set(
                    state,
                    json!({ "observed_state": code, "observed_at": now, "observed_reason": reason }),
                );
                changed = true;
            }
            return noted(plan, goal, changed);
        }
        set(
            &mut goal.continuation,
            json!({
                "observed_state": "idle", "observed_at": now, "observed_reason": "Owner is idle",
            }),
        );

        // What the goal waits for may have ended.
        let handle = plain(goal.continuation.get("job_handle"));
        if goal.state() == "waiting" && !handle.is_empty() {
            let (job_id, job_generation) = parse_handle(&handle);
            match (seen.job)(&job_id).filter(|job| job.generation == job_generation) {
                None => set(
                    &mut goal.continuation,
                    json!({
                        "state": "ready", "due_at": now,
                        "reason": "Background dependency disappeared or was superseded; \
                                   inspect current work",
                    }),
                ),
                Some(job) if job.status.is_terminal() => {
                    // How the job ended is not what became of the work: a worker that
                    // vanished leaves that unknown.
                    let evidence = [&job.log_path, &job.terminal_reason, &job.detail]
                        .into_iter()
                        .find(|text| !text.is_empty())
                        .map_or("Recorded job terminal status", String::as_str);
                    let result = json!({
                        "key": goal.continuation.get("dependency_key"),
                        "outcome": job.status.as_str(),
                        "outcome_state": job.outcome_state(),
                        "terminal_reason": job.terminal_reason,
                        "evidence": evidence,
                        "job_handle": handle,
                    });
                    set(
                        &mut goal.continuation,
                        json!({
                            "state": "ready", "due_at": now,
                            "reason": format!("Background job {}", job.status.as_str()),
                            "dependency_result": result,
                        }),
                    );
                    remember(
                        &mut plan,
                        &mut goal,
                        "dependency_result",
                        revision,
                        result,
                        now,
                    );
                }
                Some(_) => {}
            }
        }

        if number(&goal.continuation, "due_at") > now {
            // An owner that rests is seen to rest at every look: writing the goal again only
            // to say when it was last seen would be writing for nothing.
            let write = changed_beyond_observation(stored, &goal);
            return noted(plan, goal, write);
        }
        if goal.state() == "waiting" {
            // A job that still runs is no longer awaited after this wake: that is said, or
            // its end is later expected to wake someone and does not.
            let reason = if handle.is_empty() {
                "External dependency deadline passed; inspect its actual outcome".to_string()
            } else {
                format!(
                    "Background job {} was still running when its deadline passed and is no \
                     longer awaited; to be woken when it ends, name it again as the \
                     dependency in your checkpoint",
                    plain(goal.continuation.get("dependency_key"))
                )
            };
            set(
                &mut goal.continuation,
                json!({ "state": "ready", "reason": reason }),
            );
        }
        let state = &mut goal.continuation;
        let request = plain(state.get("request_id"));
        let spent = !request.is_empty() && plain(state.get("undelivered_request_id")) == request;
        if number(state, "attempts") == 0 {
            // A checkpoint or a resume began anew.
            state.remove("capacity_failures");
            state.remove("uncompleted_since");
        }
        let stalled = state.get("uncompleted_since").and_then(Value::as_i64);
        if stalled.is_some_and(|since| now - since >= WAKE_COMPLETION_CEILING_MS) {
            let reason = format!(
                "No wake of this goal has completed in {} days; {}; a person has to find out \
                 why, then resume the goal",
                WAKE_COMPLETION_CEILING_MS / 86_400_000,
                last_wake(state)
            );
            set(state, json!({ "state": "attention", "reason": reason }));
            return noted(plan, goal, true);
        }
        // Tries that failed for lack of usage are not the goal's failures.
        if number(state, "attempts") - number(state, "capacity_failures") >= limit {
            let mut last = String::new();
            let mut then = "checkpoint or resume to continue".to_string();
            if spent {
                last = format!("; {}", last_wake(state));
                if let Some(what) = person_has_to(&plain(state.get("undelivered_code"))) {
                    then = format!("{what}, then resume the goal");
                }
            }
            let reason = format!("Recovery attempt limit reached{last}; {then}");
            set(state, json!({ "state": "attention", "reason": reason }));
            return noted(plan, goal, true);
        }
        // A wake that was sent and left the owner resting again is an unfinished turn, not a
        // finished goal: it gets a new wake under a new id. So does one whose turn failed,
        // and one that was claimed for an earlier revision of the plan.
        let claimed_for = state
            .get("plan_revision")
            .and_then(Value::as_i64)
            .unwrap_or(revision);
        let mut request_id = request;
        if matches!(state_of(state), "admitted" | "queued") || spent || claimed_for != revision {
            let next = generation(state) + 1;
            state.insert("generation".to_string(), json!(next));
            request_id.clear();
        }
        if request_id.is_empty() {
            request_id = format!("{WAKE_PREFIX}{}", (seen.token_hex)(16));
        }
        let tries = number(state, "attempts") + 1;
        set(
            state,
            json!({
                "request_id": request_id, "state": "dispatching", "plan_revision": revision,
                "attempts": tries,
            }),
        );
        let claim = json!({ "request_id": request_id, "generation": generation(state) });
        remember(&mut plan, &mut goal, "wake_claim", revision, claim, now);
        // The owner reads what the goal said before this wake was noted in it.
        let prompt = self.prompt(&plan, &goal);
        let backoff = (120_000_i64 << (tries - 1).clamp(0, 5)).min(3_600_000);
        let reason = "Canonical dispatch accepted the wake";
        set(
            &mut goal.continuation,
            json!({
                "state": "admitted", "reason": reason, "lease_until": null,
                "due_at": now + backoff, "last_dispatch_at": now,
            }),
        );
        let sent = json!({ "request_id": request_id, "reason": reason });
        remember(
            &mut plan,
            &mut goal,
            "dispatch_admitted",
            revision,
            sent,
            now,
        );
        plan.goal = Some(goal);
        Looked::Wake {
            change: Change {
                plan,
                documents: Vec::new(),
            },
            request_id,
            prompt,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "wake_tests.rs"]
mod tests;
