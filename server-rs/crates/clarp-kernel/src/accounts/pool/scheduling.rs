//! Account pool pending-turn decisions, trial tracking, backoff timers, and recovery.

use super::*;

impl Pool {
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
    pub(super) fn start_parked(&mut self, back: &[Attempt], now_ms: i64, out: &mut Vec<Effect>) {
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
    pub(super) fn stopping_over(&mut self, now_ms: i64, out: &mut Vec<Effect>) {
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
    pub(super) fn after(&mut self, verdict: Verdict, now_ms: i64, out: &mut Vec<Effect>) {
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

