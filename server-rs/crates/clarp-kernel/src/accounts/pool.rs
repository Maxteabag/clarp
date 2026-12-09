use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::{
    CARRIED_POLL_MS, CARRIED_WAIT_MS, Checked, Decision, MAX_PARK_MS, MAX_RELAPSES, PARK_EXPIRED,
    PLAN_CHECKS, QUIET_MS, RECHECK_MS, STOP_WAIT_MS, Verdict, Work, decide,
};

// ---- the pool --------------------------------------------------------------------------------

/// A timer of the pool: what it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timer {
    /// The next pass of a recovery.
    Recovery,
    /// A look at the turns that wait for their model while the pool works. Only the latest
    /// one that was set counts.
    Held(u64),
    /// A pass has waited long enough for the turns it had stopped.
    Stops,
}

/// What is to be done. A pool does none of it itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// The agent's turn waits for an account: its user is shown that. Where it still runs
    /// it is stopped next ([`Effect::Stop`]).
    Pause { agent: String },
    /// The agent's turn waits for an account that serves its model, while the rest of the
    /// pool works.
    Hold { agent: String },
    /// The process of the agent's turn is to be stopped, and the pool told when nothing of
    /// it can work any more ([`Pool::stopped`]).
    Stop { agent: String },
    /// The agent's turn is taken up again. `relapsed`: it was told once already that it
    /// was taken up, and the account ran out again.
    Resume { agent: String, relapsed: bool },
    /// The agent's turn ends, with what the provider said of its plan.
    End { agent: String },
    /// The owner's selector is to be run for these models, and the pool told what it said
    /// ([`Pool::answered`]).
    Ask { models: Vec<String> },
    /// The pool is to be told when so long has passed ([`Pool::fired`]).
    Timer { timer: Timer, after_ms: i64 },
}

/// A turn of the pool, as the pool knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    agent: String,
    trace: String,
    model: String,
    /// It is still the agent's turn: nobody stopped it, removed the agent, or put another
    /// turn in its place.
    owned: bool,
    /// It waits for an account.
    parked: bool,
    /// It was parked again soon after a recovery took it up.
    relapsed: bool,
    /// Nothing of it runs.
    stopped: bool,
    /// It began a recovery by failing on its plan.
    plan: bool,
    /// How many answers of the selector since then did not serve its model.
    unserved_checks: u32,
    /// When its wait may end, where its tool said when the account it ran out on has usage
    /// again: then, and a minute more (`recovery::after_reset`).
    resets_until_ms: Option<i64>,
    /// It can be told that it is held for its model, and it can be ended.
    holds: bool,
    ends: bool,
}

impl Attempt {
    fn key(&self) -> Key {
        (self.agent.clone(), self.trace.clone())
    }
}

type Key = (String, String);

/// A pass of a recovery that is under way.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pass {
    /// It waits for the turns it had stopped.
    Stopping,
    /// It waits for the selector.
    Asking,
}

/// A turn that is about to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Starting<'a> {
    pub agent: &'a str,
    pub trace: &'a str,
    pub model: &'a str,
    /// Its agent can be shown as held for its model, and the turn can be ended by the pool.
    pub holds: bool,
    pub ends: bool,
}

/// The account pool of one tool.
#[derive(Debug, Clone, Default)]
pub struct Pool {
    /// The turns the pool knows, in the order their agents came to it.
    attempts: Vec<Attempt>,
    recovering: bool,
    pass: Option<Pass>,
    next_check_ms: i64,
    parked_since_ms: i64,
    checked_models: Vec<String>,
    /// Agents whose waiting turns a Host that started is to bring back, and until when the
    /// recovery waits for them.
    awaiting: BTreeSet<String>,
    awaiting_until_ms: i64,
    /// Turns let go at their half hour: they run and fail, and are never parked again.
    park_expired: BTreeSet<Key>,
    /// Turns let go at the reset they waited for, past their half hour: their account has
    /// usage again, so they run on. A recovery still under way for another model's later reset
    /// neither parks them again when they start nor stops them at its passes, and turns still
    /// held for their model do not hold them. Only a new failure on their account takes them
    /// up again, for its next reset; a recovery that begins anew stops them like any turn.
    released_at_reset: BTreeSet<Key>,
    /// When a recovery last took each turn up.
    resumed_at_ms: BTreeMap<Key, i64>,
    /// When each turn's present wait began.
    first_parked_ms: BTreeMap<Key, i64>,
    /// When turns of the pool were last taken up, and how many recoveries in a row a
    /// relapse followed.
    last_resumed_ms: Option<i64>,
    relapses: u32,
    /// The latest timer set for turns that wait while the pool works.
    hold_timer: u64,
    /// Turns let go at their half hour while others still waited for their model: each is
    /// the trial of whether the account now active serves that model again.
    trials: BTreeMap<Key, (String, i64)>,
    /// How many answers without its model a turn parked for its plan hears before it ends,
    /// where it is not [`PLAN_CHECKS`].
    plan_checks: Option<u32>,
    /// How many answers in a row found no account while every waiting turn waits for a
    /// reset it was told: the next asking is twice as far off after each.
    quiet_checks: u32,
    /// A confirmed login change overlapped the outstanding selector request.
    login_changed_while_asking: bool,
    /// Codex qualifies only the models included in a selector request.
    qualify_requested_models: bool,
    /// When the account has usage again for each model, as the tool of a turn of that model
    /// said in this recovery (the latest said): a fact of the machine's one login, so every
    /// waiting turn of the model waits for it, also one that was stopped with that turn or
    /// came after it and was never refused itself.
    resets_by_model: BTreeMap<String, i64>,
}

impl Pool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_codex() -> Self {
        Self {
            qualify_requested_models: true,
            ..Self::default()
        }
    }

    /// A pool whose turns parked for their plan end after `checks` answers without their
    /// model (at least one).
    #[must_use]
    pub fn ending_plans_after(mut self, checks: u32) -> Self {
        self.plan_checks = Some(checks.max(1));
        self
    }

    fn at(&self, agent: &str) -> Option<usize> {
        self.attempts
            .iter()
            .position(|attempt| attempt.agent == agent)
    }

    fn take(&mut self, agent: &str) -> Option<Attempt> {
        self.at(agent).map(|at| self.attempts.remove(at))
    }

    fn expired(&self, attempt: &Attempt) -> bool {
        self.park_expired.contains(&attempt.key())
    }

    /// Whether the turn was let go, at its half hour or at its reset, and runs on outside the
    /// recovery that let it go.
    fn runs_on(&self, attempt: &Attempt) -> bool {
        let key = attempt.key();
        self.park_expired.contains(&key) || self.released_at_reset.contains(&key)
    }

    /// The turns that wait for an account, in order.
    fn parked_now(&self) -> Vec<Attempt> {
        let waits = |attempt: &&Attempt| attempt.parked && attempt.owned && !self.runs_on(attempt);
        self.attempts.iter().filter(waits).cloned().collect()
    }

    /// While the pool works: the models the account now active does not serve and turns
    /// wait for.
    fn unserved_models(&self) -> BTreeSet<String> {
        if self.recovering {
            return BTreeSet::new();
        }
        self.parked_now()
            .into_iter()
            .map(|attempt| attempt.model)
            .collect()
    }

    fn relapsed(&self, key: &Key, now_ms: i64) -> bool {
        self.resumed_at_ms
            .get(key)
            .is_some_and(|resumed| now_ms - resumed < QUIET_MS)
    }

    /// The turn's wait begins: its clock starts, and whoever takes it up is told when it
    /// was taken up only just before.
    fn note_park(&mut self, at: usize, now_ms: i64) {
        let key = self.attempts[at].key();
        self.first_parked_ms.insert(key.clone(), now_ms);
        if self.relapsed(&key, now_ms) {
            self.attempts[at].relapsed = true;
        }
    }

    /// A turn is about to start. Whether it has to wait instead; where it does not, it
    /// runs, and the pool takes it to have a process from now on.
    pub fn register(&mut self, turn: Starting<'_>, now_ms: i64) -> (bool, Vec<Effect>) {
        let mut out = Vec::new();
        // A new turn of the agent ends what was kept of its older ones.
        let other = |key: &Key| key.0 == turn.agent && key.1 != turn.trace;
        self.park_expired.retain(|key| !other(key));
        self.released_at_reset.retain(|key| !other(key));
        self.resumed_at_ms.retain(|key, _| !other(key));
        self.first_parked_ms.retain(|key, _| !other(key));
        self.trials.retain(|key, _| !other(key));
        let attempt = Attempt {
            agent: turn.agent.to_string(),
            trace: turn.trace.to_string(),
            model: turn.model.to_string(),
            owned: true,
            parked: false,
            relapsed: false,
            stopped: false,
            plan: false,
            unserved_checks: 0,
            resets_until_ms: None,
            holds: turn.holds,
            ends: turn.ends,
        };
        let at = match self.at(turn.agent) {
            Some(at) => {
                self.attempts[at] = attempt;
                at
            }
            None => {
                self.attempts.push(attempt);
                self.attempts.len() - 1
            }
        };
        self.awaiting.remove(turn.agent);
        // Behind a recovery, or behind the turns that wait for this model already: started
        // now it would meet the same limit and stop the pool. One let go at its half hour or
        // at its reset runs all the same.
        let unserved = self.unserved_models().contains(turn.model);
        if !(self.recovering || unserved) || self.runs_on(&self.attempts[at]) {
            return (false, out);
        }
        self.attempts[at].parked = true;
        self.note_park(at, now_ms);
        let agent = turn.agent.to_string();
        out.push(if self.recovering || !turn.holds {
            Effect::Pause { agent }
        } else {
            Effect::Hold { agent }
        });
        // Parked before it started: there is no process to stop.
        self.attempts[at].stopped = true;
        // A recovery that asks the selector less often while it waits for a reset asks it
        // within a minute again for a turn that came: its model may be served.
        if self.recovering && self.quiet_checks > 0 {
            self.quiet_checks = 0;
            self.next_check_ms = self.next_check_ms.min(now_ms + RECHECK_MS);
            out.push(Effect::Timer {
                timer: Timer::Recovery,
                after_ms: (self.next_check_ms - now_ms).max(0),
            });
        }
        // It may have taken the place of a turn a pass waited for.
        self.stopping_over(now_ms, &mut out);
        (true, out)
    }

    /// The turn is over, however it ended.
    pub fn discard(&mut self, agent: &str, trace: &str, now_ms: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let key = (agent.to_string(), trace.to_string());
        self.park_expired.remove(&key);
        self.released_at_reset.remove(&key);
        self.resumed_at_ms.remove(&key);
        self.first_parked_ms.remove(&key);
        self.trials.remove(&key);
        if self
            .at(agent)
            .is_some_and(|at| self.attempts[at].trace == trace)
        {
            self.take(agent);
        }
        // A pass may have waited for it to stop.
        self.stopping_over(now_ms, &mut out);
        out
    }

    /// The turn is no longer the agent's: its user stopped it, the agent was removed, or
    /// another turn was put in its place. A recovery lets it go at its next pass.
    pub fn disown(&mut self, agent: &str, now_ms: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        if let Some(at) = self.at(agent) {
            self.attempts[at].owned = false;
        }
        self.stopping_over(now_ms, &mut out);
        out
    }

    /// Whether the turn waits for an account with no process left: whoever stops it has
    /// nothing to stop.
    pub fn parked(&self, agent: &str, trace: &str) -> bool {
        self.at(agent).is_some_and(|at| {
            let attempt = &self.attempts[at];
            attempt.trace == trace && attempt.parked && attempt.stopped
        })
    }

    /// The tool of the agent's turn said when the account it ran out on has usage again. The
    /// turn, and every other waiting turn of its model, waits until then where that is longer
    /// than half an hour, and is let go then. Told after the pool took the turn
    /// ([`Pool::request`]): a turn the pool did not take waits for nothing, and says nothing
    /// of the model to the others. A time that is over, or further than a week, is no reset
    /// to wait for.
    pub fn out_until(&mut self, agent: &str, trace: &str, resets_at_ms: i64, now_ms: i64) {
        if let Some(at) = self
            .at(agent)
            .filter(|at| self.attempts[*at].trace == trace && self.attempts[*at].parked)
        {
            let until = crate::recovery::after_reset(Some(resets_at_ms), now_ms);
            self.attempts[at].resets_until_ms = until;
            if let Some(until) = until {
                let model = self.attempts[at].model.clone();
                self.resets_by_model.insert(model, until);
            }
        }
    }

    /// When the turn's wait may end at its account's reset: its own tool's word, or that of
    /// another turn of its model in this recovery.
    fn resets_until(&self, attempt: &Attempt) -> Option<i64> {
        attempt
            .resets_until_ms
            .or_else(|| self.resets_by_model.get(&attempt.model).copied())
    }

    /// A recovery is over. What its turns were told of their account stands for the turns of
    /// the model that still wait (an answer for some of the models holds the others), and is
    /// no word on the next recovery.
    fn recovered(&mut self, now_ms: i64) {
        self.recovering = false;
        self.quiet_checks = 0;
        self.forget_resets(now_ms);
    }

    /// Forgets the reset of a model that is over, or that no waiting turn waits for any more.
    fn forget_resets(&mut self, now_ms: i64) {
        let waiting: BTreeSet<String> = self
            .attempts
            .iter()
            .filter(|attempt| attempt.parked && attempt.owned)
            .map(|attempt| attempt.model.clone())
            .collect();
        self.resets_by_model
            .retain(|model, at| *at > now_ms && waiting.contains(model));
    }

    /// When the turn's own wait is half an hour old.
    fn half_hour(&self, attempt: &Attempt, now_ms: i64) -> i64 {
        let since = self.first_parked_ms.get(&attempt.key()).copied();
        since.unwrap_or(now_ms) + MAX_PARK_MS
    }

    /// Whether the turn waits past its half hour for a reset it was told: let go then, it may
    /// be parked again for a next one. A reset that came before its half hour is none.
    fn waits_for_reset(&self, attempt: &Attempt, now_ms: i64) -> bool {
        let half_hour = self.half_hour(attempt, now_ms);
        self.resets_until(attempt).is_some_and(|at| at > half_hour)
    }

    /// A turn failed on its account. Whether the pool takes it up: where it does not, the
    /// turn ends on that failure, and its user is told. `selector`: whether the owner has a
    /// selector for this pool. `plan`: the provider said that the account does not offer the
    /// turn's model, which is a fact about one turn and not about the account's limits.
    pub fn request(
        &mut self,
        agent: &str,
        trace: &str,
        selector: bool,
        plan: bool,
        now_ms: i64,
    ) -> (bool, Vec<Effect>) {
        let mut out = Vec::new();
        let Some(trigger) = self.at(agent) else {
            return (false, out);
        };
        if !selector || self.attempts[trigger].trace != trace {
            return (false, out);
        }
        let key = self.attempts[trigger].key();
        if self.expired(&self.attempts[trigger]) {
            // Its half hour is over, and its model is still not served.
            self.trials.remove(&key);
            return (false, out);
        }
        let relapsed = self.relapsed(&key, now_ms);
        if plan && relapsed {
            // Taken up onto an account said to offer the model, and it does not.
            return (false, out);
        }
        // Let go at its reset, and out again: it waits once more, for the next reset its
        // tool names, from now.
        let released = self.released_at_reset.remove(&key);
        if self.recovering {
            if self.qualify_requested_models {
                self.attempts[trigger].plan |= plan;
            }
            if released {
                self.attempts[trigger].parked = true;
                self.note_park(trigger, now_ms);
                out.push(Effect::Pause {
                    agent: agent.to_string(),
                });
            }
            return (true, out);
        }
        if plan {
            // The others run fine: nothing is stopped for one turn's model.
            let runs =
                |(at, other): (usize, &Attempt)| at != trigger && other.owned && !other.parked;
            if self.attempts.iter().enumerate().any(runs) {
                return (false, out);
            }
            self.attempts[trigger].plan = true;
        } else if self
            .last_resumed_ms
            .is_none_or(|resumed| now_ms - resumed >= QUIET_MS)
        {
            // Ten quiet minutes: this is a new limit.
            self.relapses = 0;
        } else {
            // The last recovery's answer did not hold. Asked again, later each time; a
            // turn that keeps relapsing ends here.
            self.relapses += 1;
            if relapsed && self.relapses >= MAX_RELAPSES {
                return (false, out);
            }
            let wait = RECHECK_MS << (self.relapses.min(MAX_RELAPSES - 1) - 1);
            self.next_check_ms = self.next_check_ms.max(now_ms + wait);
        }
        // A recovery begins anew: every turn that runs is stopped for it, also one that was let
        // go at its reset by the one before.
        self.released_at_reset.clear();
        self.recovering = true;
        self.quiet_checks = 0;
        self.parked_since_ms = now_ms;
        for at in 0..self.attempts.len() {
            let attempt = &self.attempts[at];
            if attempt.parked || !attempt.owned || self.expired(attempt) {
                continue; // parked already (its clock runs from that), or not to be parked
            }
            self.attempts[at].parked = true;
            self.note_park(at, now_ms);
            out.push(Effect::Pause {
                agent: self.attempts[at].agent.clone(),
            });
        }
        out.push(Effect::Timer {
            timer: Timer::Recovery,
            after_ms: 0,
        });
        (true, out)
    }

    /// A Host that starts takes up a recovery that was under way when the one before it
    /// stopped, with the time it began, so that a restart never makes a turn wait longer
    /// than a turn may. `since_ms`: when its turns were first parked. `agents`: whose
    /// waiting turns are to come back.
    pub fn carried(
        &mut self,
        selector: bool,
        since_ms: i64,
        agents: &[String],
        now_ms: i64,
    ) -> (bool, Vec<Effect>) {
        if !selector || self.recovering {
            return (false, Vec::new());
        }
        self.recovering = true;
        self.quiet_checks = 0;
        self.parked_since_ms = since_ms.min(now_ms);
        self.next_check_ms = 0;
        self.awaiting = agents
            .iter()
            .filter(|agent| self.at(agent).is_none())
            .cloned()
            .collect();
        self.awaiting_until_ms = now_ms + CARRIED_WAIT_MS;
        let timer = Effect::Timer {
            timer: Timer::Recovery,
            after_ms: 0,
        };
        (true, vec![timer])
    }

    /// Restore the same account failure the actor persisted, including its model and reset.
    pub fn carry_turn(
        &mut self,
        turn: Starting<'_>,
        since_ms: i64,
        plan: bool,
        reset: Option<i64>,
        now: i64,
    ) -> Vec<Effect> {
        let (_, mut effects) = self.carried(true, since_ms, &[turn.agent.to_owned()], now);
        effects.extend(self.register(turn, now).1);
        if let Some(at) = self.at(turn.agent) {
            self.attempts[at].plan = self.qualify_requested_models && plan;
        }
        if let Some(reset) = reset {
            self.out_until(turn.agent, turn.trace, reset, now);
        }
        effects
    }

    /// Someone else changed the machine's login (the owner, the desk of seats) to an
    /// account known to serve the models `serves` accepts. The turns that wait for them
    /// while the pool works start now: how many. Nothing is stopped and nobody is asked.
    /// During a recovery nothing is done and nothing is answered: its own pass asks the
    /// selector, and whoever reports must report again.
    pub fn served(
        &mut self,
        serves: impl Fn(&str) -> bool,
        now_ms: i64,
    ) -> (Option<usize>, Vec<Effect>) {
        let mut out = Vec::new();
        if self.recovering {
            return (None, out);
        }
        let back: Vec<Attempt> = self
            .parked_now()
            .into_iter()
            .filter(|attempt| serves(&attempt.model))
            .collect();
        self.start_parked(&back, now_ms, &mut out);
        (Some(back.len()), out)
    }

    /// The account desk confirmed a new login after draining its tool. A recovery that
    /// already sent a selector finishes its own pass. Between passes the new information
    /// takes up the waiting models it covers.
    pub fn login_available(&mut self, serves: impl Fn(&str) -> bool, now: i64) -> Vec<Effect> {
        if !self.recovering {
            return self.served(serves, now).1;
        }
        if self.pass.is_some() || self.attempts.iter().any(|a| a.owned && !a.stopped) {
            return Vec::new();
        }
        let models = self
            .parked_now()
            .into_iter()
            .filter(|a| serves(&a.model))
            .map(|a| a.model)
            .collect();
        let mut effects = Vec::new();
        self.after(Verdict::Only(models), now, &mut effects);
        effects
    }

    /// A new Codex login or quota reading may serve waiting turns. Only the selector
    /// qualifies models. Bring its next check forward without stopping working turns.
    pub fn recheck_available(&mut self, switched: bool, now: i64) -> Vec<Effect> {
        if switched && self.pass == Some(Pass::Asking) {
            self.login_changed_while_asking = true;
        }
        if self.pass.is_some() || self.parked_now().is_empty() {
            return Vec::new();
        }
        // A retry on the same login already contradicted the last qualification.
        // Another positive quota reading of that login cannot cancel relapse backoff.
        if !switched && self.relapses > 0 && now < self.next_check_ms {
            return Vec::new();
        }
        self.next_check_ms = now;
        self.fired(Timer::Recovery, now)
    }

    /// The turns that are still their agents', the others forgotten; without those let go
    /// at their half hour or at their reset, which run and are not parked again.
    fn pending(&mut self) -> Vec<Attempt> {
        self.attempts.retain(|attempt| attempt.owned);
        let waits = |attempt: &&Attempt| !self.runs_on(attempt);
        self.attempts.iter().filter(waits).cloned().collect()
    }

    fn decided(&self, pending: &[Attempt], verdict: Checked, now_ms: i64) -> Decision {
        let work: Vec<Work<'_>> = pending
            .iter()
            .map(|attempt| Work {
                model: &attempt.model,
                stopped: attempt.stopped,
            })
            .collect();
        // A recovery whose turns wait for a reset they were told is let go at the last of
        // them, where that is after its half hour: its clock runs from so much later.
        let reset = pending
            .iter()
            .filter_map(|attempt| self.resets_until(attempt))
            .max();
        let since = reset.map_or(self.parked_since_ms, |at| {
            self.parked_since_ms.max(at - MAX_PARK_MS)
        });
        decide(
            &work,
            verdict,
            since,
            self.next_check_ms,
            &self.checked_models,
            now_ms,
        )
    }

    /// How long until the selector is asked again, after an answer that found no account. Where
    /// every waiting turn waits for a reset it was told, nothing is likely to change before:
    /// asked a minute later, then two, four and eight minutes, and at the first reset at the
    /// latest. Otherwise a minute later, as always.
    fn next_asking(&mut self, pending: &[Attempt], checked: Checked, now_ms: i64) -> i64 {
        let first = pending
            .iter()
            .map(|attempt| self.resets_until(attempt).filter(|at| *at > now_ms))
            .collect::<Option<Vec<i64>>>()
            .and_then(|resets| resets.into_iter().min());
        let Some(first) = first.filter(|_| checked == Checked::No) else {
            self.quiet_checks = 0;
            return RECHECK_MS;
        };
        let gap = (RECHECK_MS << self.quiet_checks.min(3)).min(first - now_ms);
        self.quiet_checks += 1;
        self.next_check_ms = now_ms + gap;
        gap
    }

    /// Takes out the turns whose own wait is half an hour old, or as old as its account's
    /// reset where that is later. One that waited for no reset is never parked again. One
    /// that did runs on while the recovery waits for other models' later resets, and is
    /// parked again only where its account is out once more and its tool says until when: it
    /// waits for that reset as well, as a turn of a Host that follows the login does.
    fn take_overdue(&mut self, attempts: &[Attempt], now_ms: i64) -> Vec<Attempt> {
        let old = |attempt: &&Attempt| {
            let half_hour = self.half_hour(attempt, now_ms);
            now_ms
                >= self
                    .resets_until(attempt)
                    .map_or(half_hour, |at| at.max(half_hour))
        };
        let overdue: Vec<Attempt> = attempts.iter().filter(old).cloned().collect();
        for attempt in &overdue {
            let told = self.waits_for_reset(attempt, now_ms);
            self.take(&attempt.agent);
            if told {
                self.released_at_reset.insert(attempt.key());
            } else {
                self.park_expired.insert(attempt.key());
            }
        }
        overdue
    }

    /// The turns let go at their half hour run, and fail where their users see it.
    fn release(overdue: &[Attempt], out: &mut Vec<Effect>) {
        out.extend(overdue.iter().filter(|attempt| attempt.owned).map(resumed));
    }

    /// A turn let go at its half hour, while others still wait for its model, is their trial.
    fn note_trials(&mut self, released: &[Attempt], parked: &[Attempt], now_ms: i64) {
        for attempt in released {
            if parked.iter().any(|waits| waits.model == attempt.model) {
                self.trials
                    .insert(attempt.key(), (attempt.model.clone(), now_ms));
            }
        }
    }

    /// The models a trial has shown the account now active to serve again: its turn, let
    /// go a minute ago or more, still runs and has met no failure on its account. A trial
    /// that is over, either way, proves nothing more.
    fn proven(&mut self, now_ms: i64) -> BTreeSet<String> {
        let mut proven = BTreeSet::new();
        let due: Vec<Key> = self
            .trials
            .iter()
            .filter(|(_, (_, released))| now_ms - released >= RECHECK_MS)
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            let Some((model, _)) = self.trials.remove(&key) else {
                continue;
            };
            let runs = self.at(&key.0).is_some_and(|at| {
                let attempt = &self.attempts[at];
                attempt.trace == key.1 && attempt.owned && !attempt.parked
            });
            if runs {
                proven.insert(model);
            }
        }
        proven
    }

    /// Starts turns that waited while the pool worked: their model is served again.
    fn start_parked(&mut self, back: &[Attempt], now_ms: i64, out: &mut Vec<Effect>) {
        if back.is_empty() {
            return;
        }
        self.last_resumed_ms = Some(now_ms);
        // All of them out first: a turn that is taken up comes back as a turn that starts,
        // and must not find the others still waiting. Their model is served: what was said
        // of its reset is over.
        for attempt in back {
            self.take(&attempt.agent);
        }
        self.forget_resets(now_ms);
        for attempt in back {
            self.resumed_at_ms.insert(attempt.key(), now_ms);
            out.push(resumed(attempt));
        }
    }

    fn arm_hold(&mut self, out: &mut Vec<Effect>) {
        self.hold_timer += 1;
        out.push(Effect::Timer {
            timer: Timer::Held(self.hold_timer),
            after_ms: RECHECK_MS,
        });
    }

    /// Whether what follows is a pass of a recovery. `held`: the timer of a look at turns
    /// that wait while the pool works; a recovery's own passes have none.
    ///
    /// Outside a recovery, turns can wait for a model the account now active does not
    /// serve while the turns it does serve work. For them nothing is done to the others:
    /// no turn is stopped, and the selector, which changes the machine's login while it
    /// looks, is not run. Each such turn is let go at its own half hour. Only when no turn
    /// of the pool runs does a recovery begin for what waits.
    fn begin(&mut self, held: Option<u64>, now_ms: i64, out: &mut Vec<Effect>) -> bool {
        if self.recovering {
            return held.is_none(); // the recovery has its own passes
        }
        if held.is_some_and(|timer| timer != self.hold_timer) {
            return false;
        }
        let mut parked = self.parked_now();
        let overdue = self.take_overdue(&parked, now_ms);
        parked.retain(|attempt| !overdue.contains(attempt));
        // The model is served again: the turns that waited for it start, and with none of
        // them waiting a new one for it runs at once.
        let proven = self.proven(now_ms);
        let back: Vec<Attempt> = parked
            .iter()
            .filter(|attempt| proven.contains(&attempt.model))
            .cloned()
            .collect();
        parked.retain(|attempt| !back.contains(attempt));
        self.start_parked(&back, now_ms, out);
        self.note_trials(&overdue, &parked, now_ms);
        let running = self
            .attempts
            .iter()
            .any(|attempt| attempt.owned && !attempt.parked);
        let begin = !parked.is_empty() && !running;
        if begin {
            self.recovering = true;
            self.quiet_checks = 0;
            self.parked_since_ms = now_ms;
        } else if !parked.is_empty() {
            self.arm_hold(out);
        }
        Self::release(&overdue, out);
        // A reset that is over, or that no held turn waits for, is said no more.
        self.forget_resets(now_ms);
        begin
    }

    /// A timer of the pool came due.
    pub fn fired(&mut self, timer: Timer, now_ms: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        if timer == Timer::Stops {
            if self.pass == Some(Pass::Stopping) {
                // A turn did not stop in time. Nothing is asked while it may still run: the
                // waiting turns wait on for a later pass, as after a selector that could not
                // be run, and are let go at their half hour all the same.
                self.pass = None;
                self.after(Verdict::Failed, now_ms, &mut out);
            }
            return out;
        }
        if self.pass.is_some() {
            // A pass is under way, and goes on when it is told what it waits for.
            return out;
        }
        let held = match timer {
            Timer::Held(number) => Some(number),
            Timer::Recovery | Timer::Stops => None,
        };
        if held.is_some() && !self.begin(held, now_ms, &mut out) {
            return out;
        }
        if !self.begin(None, now_ms, &mut out) {
            return out;
        }
        let pending = self.pending();
        if matches!(
            self.decided(&pending, Checked::NotYet, now_ms),
            Decision::Kill { .. }
        ) {
            let runs: Vec<String> = pending
                .iter()
                .filter(|attempt| !attempt.stopped)
                .map(|attempt| attempt.agent.clone())
                .collect();
            self.pass = Some(Pass::Stopping);
            out.extend(runs.into_iter().map(|agent| Effect::Stop { agent }));
            out.push(Effect::Timer {
                timer: Timer::Stops,
                after_ms: STOP_WAIT_MS,
            });
            return out;
        }
        self.stopped_all(now_ms, &mut out);
        out
    }

    /// Nothing of the agent's turn can work any more.
    pub fn stopped(&mut self, agent: &str, now_ms: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        if let Some(at) = self.at(agent) {
            self.attempts[at].stopped = true;
        }
        self.stopping_over(now_ms, &mut out);
        out
    }

    /// A pass that waits for turns to stop goes on when none of them runs any more.
    fn stopping_over(&mut self, now_ms: i64, out: &mut Vec<Effect>) {
        if self.pass != Some(Pass::Stopping) {
            return;
        }
        let runs = |attempt: &Attempt| attempt.owned && !attempt.stopped && !self.runs_on(attempt);
        if self.attempts.iter().any(runs) {
            return;
        }
        self.pass = None;
        self.stopped_all(now_ms, out);
    }

    /// The pass, once nothing of the pool runs: is it time to ask the selector?
    fn stopped_all(&mut self, now_ms: i64, out: &mut Vec<Effect>) {
        let pending = self.pending();
        if pending.is_empty() && !self.awaiting.is_empty() && now_ms < self.awaiting_until_ms {
            // A recovery that was taken up, whose turns are not back yet: ending it now
            // would run them unasked when they come.
            out.push(Effect::Timer {
                timer: Timer::Recovery,
                after_ms: CARRIED_POLL_MS,
            });
            return;
        }
        self.awaiting.clear();
        match self.decided(&pending, Checked::NotYet, now_ms) {
            Decision::Release { .. } => self.recovered(now_ms),
            Decision::Park { delay_ms, .. } => out.push(Effect::Timer {
                timer: Timer::Recovery,
                after_ms: delay_ms,
            }),
            // A turn that still runs, though this pass stopped all it had found: it came
            // meanwhile, and gets a pass of its own at once.
            Decision::Kill { .. } => out.push(Effect::Timer {
                timer: Timer::Recovery,
                after_ms: 0,
            }),
            Decision::Check { models } => {
                self.next_check_ms = now_ms + RECHECK_MS;
                self.checked_models.clone_from(&models);
                self.pass = Some(Pass::Asking);
                out.push(Effect::Ask { models });
            }
            Decision::Resume { .. } => {}
        }
    }

    /// The selector answered.
    pub fn answered(&mut self, verdict: Verdict, now_ms: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        if self.pass != Some(Pass::Asking) {
            return out;
        }
        self.pass = None;
        if std::mem::take(&mut self.login_changed_while_asking) {
            self.next_check_ms = now_ms;
            self.stopped_all(now_ms, &mut out);
            return out;
        }
        // "All" covers the request that was sent. A different model may have
        // joined the pool while the selector ran.
        let verdict = match verdict {
            Verdict::All if self.qualify_requested_models => {
                Verdict::Only(self.checked_models.iter().cloned().collect())
            }
            other => other,
        };
        self.after(verdict, now_ms, &mut out);
        out
    }

    /// What follows an answer of the selector, or the lack of one.
    fn after(&mut self, verdict: Verdict, now_ms: i64, out: &mut Vec<Effect>) {
        let mut pending = self.pending();
        let served = match &verdict {
            Verdict::Only(models) => Some(models.clone()),
            _ => None,
        };
        // A turn parked for its plan has heard one more answer that does not serve its
        // model. After three of them it ends, with what the provider said. Nothing else
        // ends here: a limit is waited out to the half hour.
        let mut ended = Vec::new();
        if verdict == Verdict::NoAccount || served.is_some() {
            for attempt in &mut pending {
                let unserved = served
                    .as_ref()
                    .is_none_or(|served| !served.contains(&attempt.model));
                if attempt.plan
                    && unserved
                    && (!self.qualify_requested_models
                        || self.checked_models.contains(&attempt.model))
                {
                    attempt.unserved_checks += 1;
                    if let Some(at) = self.at(&attempt.agent) {
                        self.attempts[at].unserved_checks = attempt.unserved_checks;
                    }
                    let most = self.plan_checks.unwrap_or(PLAN_CHECKS);
                    if attempt.ends && attempt.unserved_checks >= most {
                        ended.push(attempt.clone());
                    }
                }
            }
        }
        for attempt in &ended {
            self.take(&attempt.agent);
        }
        pending.retain(|attempt| !ended.iter().any(|gone| gone.agent == attempt.agent));
        // An answer for some of the models: the turns it covers are taken up, the others
        // wait on, each in its own wait.
        let mut waiting = Vec::new();
        let mut checked = match verdict {
            Verdict::All => Checked::Yes,
            Verdict::NoAccount => Checked::No,
            Verdict::NoAnswer => Checked::NoAnswer,
            Verdict::Failed => Checked::Failed,
            Verdict::Only(_) => Checked::No, // it serves none of them now, unless it does:
        };
        if let Some(served) = &served {
            let covers = |attempt: &Attempt| served.contains(&attempt.model);
            if pending.iter().any(covers) {
                waiting = pending.iter().filter(|a| !covers(a)).cloned().collect();
                pending.retain(covers);
                checked = Checked::Yes;
            }
        }
        // A turn that waited while the pool worked is let go when its own wait is half an
        // hour old, though this recovery began later.
        let mut old = waiting.clone();
        if checked != Checked::Yes {
            old.extend(pending.iter().cloned());
        }
        let overdue = self.take_overdue(&old, now_ms);
        pending.retain(|attempt| !overdue.contains(attempt));
        waiting.retain(|attempt| !overdue.contains(attempt));
        self.note_trials(&overdue, &waiting, now_ms);
        let decision = self.decided(&pending, checked, now_ms);
        match &decision {
            Decision::Resume { .. } => {
                self.last_resumed_ms = Some(now_ms);
                // All of them out first, as above.
                for attempt in &pending {
                    self.take(&attempt.agent);
                }
                // The reset of a model whose turns are held stands for them.
                self.recovered(now_ms);
                for attempt in &pending {
                    if attempt.owned {
                        self.resumed_at_ms.insert(attempt.key(), now_ms);
                        out.push(resumed(attempt));
                    }
                }
                if !waiting.is_empty() {
                    for attempt in &waiting {
                        if attempt.holds && attempt.owned {
                            out.push(Effect::Hold {
                                agent: attempt.agent.clone(),
                            });
                        }
                    }
                    self.arm_hold(out);
                }
            }
            Decision::Release { reason } => {
                if *reason == PARK_EXPIRED {
                    // Those that waited for a reset they were told may wait for the next.
                    for attempt in &pending {
                        let key = attempt.key();
                        if self.waits_for_reset(attempt, now_ms) {
                            self.released_at_reset.insert(key);
                        } else {
                            self.park_expired.insert(key);
                        }
                    }
                    self.attempts.clear();
                }
                self.recovered(now_ms);
            }
            _ => {}
        }
        for attempt in &ended {
            if attempt.owned {
                out.push(Effect::End {
                    agent: attempt.agent.clone(),
                });
            }
        }
        Self::release(&overdue, out);
        match decision {
            Decision::Resume { .. } => {}
            Decision::Release { reason } => {
                if reason == PARK_EXPIRED {
                    // Half an hour without an account: the turns run and fail where their
                    // users see it, instead of waiting for ever.
                    out.extend(pending.iter().filter(|a| a.owned).map(resumed));
                }
            }
            Decision::Park { delay_ms, reason } => {
                let delay_ms = if reason == "no-account" {
                    self.next_asking(&pending, checked, now_ms)
                } else {
                    self.quiet_checks = 0;
                    delay_ms
                };
                out.push(Effect::Timer {
                    timer: Timer::Recovery,
                    after_ms: delay_ms,
                });
            }
            Decision::Kill { .. } | Decision::Check { .. } => {}
        }
    }

    /// The first turn the pool knows that is still its agent's, in the order the agents came
    /// to the pool: the turn a recovery the Quota keeper asks for begins with (the
    /// coordinator's `candidates[0]` of `janitor_autonomy.runtime_recover`). Its agent and trace.
    pub fn first_owned(&self) -> Option<(String, String)> {
        let first = self.attempts.iter().find(|attempt| attempt.owned)?;
        Some((first.agent.clone(), first.trace.clone()))
    }

    /// Whether a recovery is under way.
    pub fn recovering(&self) -> bool {
        self.recovering
    }

    /// Whether a pass of it waits for something it asked for.
    pub fn checking(&self) -> bool {
        self.pass.is_some()
    }

    /// The agents whose turns wait for an account, by name.
    pub fn waiting(&self) -> Vec<String> {
        let mut waiting: Vec<String> = self
            .attempts
            .iter()
            .filter(|attempt| attempt.parked && attempt.owned)
            .map(|attempt| attempt.agent.clone())
            .collect();
        waiting.sort();
        waiting
    }

    /// When the recovery under way began: a Host that stops hands this on to the one that
    /// starts ([`Pool::carried`]).
    pub fn parked_since_ms(&self) -> Option<i64> {
        self.recovering.then_some(self.parked_since_ms)
    }

    /// How the pool stands, for whoever looks into it: what the Python coordinator's own
    /// fields say, under names of this Host.
    pub fn stood(&self, now_ms: i64) -> Value {
        let mut turns: Vec<Value> = self
            .attempts
            .iter()
            .filter(|attempt| attempt.owned)
            .map(|attempt| {
                json!([
                    attempt.agent,
                    attempt.trace,
                    attempt.model,
                    attempt.parked,
                    attempt.plan,
                    attempt.unserved_checks
                ])
            })
            .collect();
        turns.sort_by_key(Value::to_string);
        let released: Vec<Value> = self
            .park_expired
            .iter()
            .map(|key| json!([key.0, key.1]))
            .collect();
        let trials: Vec<Value> = self
            .trials
            .iter()
            .map(|(key, (model, _))| json!([key.0, key.1, model]))
            .collect();
        let mut stood = json!({
            "recovering": self.recovering,
            "waiting": self.waiting(),
            "relapses": self.relapses,
            "next_check_in_ms": (self.next_check_ms - now_ms).max(0),
            "released": released,
            "trials": trials,
            "turns": turns,
        });
        // A recovery that waits for a reset says which and how far its asking is spaced: it
        // may last hours. Absent otherwise, as the Python coordinator has no such fields.
        if !self.resets_by_model.is_empty() || self.quiet_checks > 0 {
            stood["resets_until_ms"] = json!(self.resets_by_model);
            stood["quiet_checks"] = json!(self.quiet_checks);
        }
        // The turns let go at their reset, which run on; absent where there are none.
        if !self.released_at_reset.is_empty() {
            let released: Vec<Value> = self
                .released_at_reset
                .iter()
                .map(|key| json!([key.0, key.1]))
                .collect();
            stood["released_at_reset"] = json!(released);
        }
        stood
    }
}

fn resumed(attempt: &Attempt) -> Effect {
    Effect::Resume {
        agent: attempt.agent.clone(),
        relapsed: attempt.relapsed,
    }
}

