mod scheduling;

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

}
