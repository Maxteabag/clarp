use super::*;

impl Worker {
    pub(in crate::agent) fn finish_native_reply(
        &mut self,
        result: Result<Snapshot, String>,
        answer: Option<GoalAnswer>,
    ) -> Result<(), ActorError> {
        if answer.is_some() {
            self.native.mutation = false;
        }
        let result = match result {
            Ok(state) => {
                self.observe_native(state)?;
                Ok(self.native.goal())
            }
            Err(error) => {
                self.reconcile_native();
                // Whoever asked for the goal is told of a missing folder in a sentence.
                let sentence = clarp_kernel::failures::missing_folder(&error)
                    .map(clarp_kernel::failures::folder_missing_sentence);
                Err(sentence.unwrap_or(error))
            }
        };
        if let Some(answer) = answer {
            let _ = answer.send(Ok(result));
        }
        Ok(())
    }

    pub(in crate::agent) fn lost_native_watch(&mut self) {
        self.native.watching = false;
        self.native.idle_lane = false;
        self.reconcile_native();
    }

    /// Resolve unknown activation by a provider read. A recorded Stop can
    /// repeat its pause after observing that the provider still reports active.
    pub(in crate::agent) fn reconcile_native(&mut self) {
        let Some(record) = self.native.record.as_ref() else {
            return;
        };
        if self.native.reconciling
            || self.native.mutation
            || !(matches!(record.lane, Ownership::Acquiring | Ownership::Stopping)
                || (matches!(record.lane, Ownership::Owned | Ownership::SchedulerHold)
                    && record
                        .goal
                        .as_ref()
                        .is_some_and(|goal| goal.status == GoalStatus::Active)
                    && !self.native.watching))
        {
            return;
        }
        self.native.reconciling = true;
        let stopping = record.lane == Ownership::Stopping;
        let thread = record.thread.clone();
        let lane = self.lane();
        let launcher = self.setup.launcher.clone();
        let profile = self.setup.profile.clone();
        let login = self.native_login();
        let tx = self.tx.clone();
        self.setup.runtime.spawn_blocking(move || {
            let result = lane
                .start(
                    &launcher,
                    &profile,
                    &login,
                    Some(&thread),
                    None,
                    Want::Needed,
                )
                .and_then(|child| {
                    reap(child);
                    if stopping {
                        lane.recover_stop()
                    } else {
                        lane.ask(Request::Probe)
                    }
                });
            let _ = tx.send(Ask::NativeGoalReconciled(
                result.map_err(|error| error.to_string()),
            ));
        });
    }

    pub(in crate::agent) fn finish_native_reconcile(
        &mut self,
        result: Result<Snapshot, String>,
    ) -> Result<(), ActorError> {
        self.native.reconciling = false;
        if let Ok(state) = result {
            self.observe_native(state)?;
        }
        Ok(())
    }

    pub(in crate::agent) fn retire_native(&mut self) {
        let Some(record) = self.native.record.as_ref() else {
            return;
        };
        // While chat turns run on the lane, a goal that is done leaves the lane to them: its
        // thread goes back to the chat turns, and the lane leaves when it has been idle.
        if record.lane == Ownership::Owned
            && record
                .goal
                .as_ref()
                .is_none_or(|goal| goal.status == GoalStatus::Complete)
            && !self.native.retiring
            && self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.status().live.is_none())
            && self.chat_lane()
        {
            let thread = record.thread.clone();
            let _ = self.finish_native_retirement(&thread, true);
            return;
        }
        if self.native.retiring
            || self.native.retirement_failed
            || record.lane != Ownership::Owned
            || record
                .goal
                .as_ref()
                .is_some_and(|goal| goal.status != GoalStatus::Complete)
            || self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.status().live.is_some())
        {
            return;
        }
        self.native.retiring = true;
        let lane = self.lane();
        let tx = self.tx.clone();
        let thread = record.thread.clone();
        self.setup.runtime.spawn_blocking(move || {
            let result = lane.ask(Request::Retire).or_else(|error| {
                if lane.released()? {
                    Ok(Snapshot {
                        thread: thread.clone(),
                        instance: 0,
                        revision: 0,
                        known_goal: false,
                        deferred_goal: false,
                        available: false,
                        claim: None,
                        native_turn: None,
                        goal: None,
                        options: String::new(),
                        model: None,
                        effort: None,
                        idle_ms: 0,
                        memory_bytes: None,
                        working: None,
                    })
                } else {
                    Err(error)
                }
            });
            let _ = tx.send(Ask::NativeGoalRetired {
                thread,
                released: result.is_ok(),
            });
        });
    }

    pub(in crate::agent) fn finish_native_retirement(
        &mut self,
        thread: &str,
        released: bool,
    ) -> Result<(), ActorError> {
        self.native.retiring = false;
        self.native.retirement_failed = !released;
        if released
            && let Some(mut record) = self.native.record.clone()
            && record.thread == thread
        {
            record.lane = Ownership::Exec;
            self.keep_native(record)?;
        }
        if let Some(order) = self.native.after_retire.take() {
            self.carry_out(clarp_actor::Action::Launch(order));
        }
        Ok(())
    }

    pub(in crate::agent) fn watch_native(&mut self) {
        if !self.native.owns() || self.native.watching {
            return;
        }
        self.native.watching = true;
        let lane = self.lane();
        let tx = self.tx.clone();
        let watcher = std::thread::Builder::new()
            .name("codex-lane-watch".into())
            .spawn(move || {
                let _ = lane.watch(|state| tx.send(Ask::NativeGoalSeen(state)).is_ok());
                let _ = tx.send(Ask::NativeGoalWatchLost);
            });
        if watcher.is_err() {
            self.native.watching = false;
}

    }
}

pub(super) fn reap(child: Option<std::process::Child>) {
    if let Some(mut child) = child {
        let _ = std::thread::Builder::new()
            .name("codex-lane-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}
