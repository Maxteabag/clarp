//! The timed checks of the thread: goals, jobs, previews and stalls.

use super::*;

impl Worker {
    /// Looks whether somebody still runs the agent's running jobs, and ends the ones nobody
    /// does. A job whose process is gone drops out here at once, not a timeout later.
    /// Looks at the agent's goals: notes what happened around them, and wakes the agent for
    /// one that is due while it rests.
    pub(super) fn check_goals(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        self.goals_looked_at = now;
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        if actor.moved().is_some() || actor.goals().watched().next().is_none() {
            return Ok(());
        }
        let watched: Vec<String> = actor
            .goals()
            .watched()
            .map(|plan| plan.plan_id.clone())
            .collect();
        let mut outs = Vec::new();
        for plan_id in watched {
            // Read anew for every goal: a wake for one makes the agent busy for the next.
            let status = actor.status();
            // What a Stop left held is not work the agent still has: nothing runs it until
            // someone resumes it, and a goal that is being worked was resumed after that Stop.
            let resting = status.live.is_none() && (status.waiting.is_empty() || status.paused);
            // An agent that waits for an answer it said it cannot go on without is not woken
            // to go on. A card asked without that does not hold it: the agent goes on with
            // other work meanwhile, and its jobs and timers must still reach it.
            let busy = if actor.artifacts().has_blocking_decision(now) {
                Some(("approval", "Waiting for an answer or approval"))
            } else if resting {
                None
            } else {
                Some(("working", "Owner has live or queued work"))
            };
            let last = status.last.as_ref().filter(|_| status.live.is_none());
            let rested = last.and_then(seen_end);
            let looked = {
                let actor = &*actor;
                let jobs = actor.jobs();
                let wake = |request: &str| {
                    let end = actor.end_of(&wake_message_id(request)).ok().flatten()?;
                    // Why a turn failed is known of the last one that ended.
                    let known = status.last.as_ref().filter(|last| last.id.0 == end.turn);
                    Some(known.and_then(seen_end).unwrap_or(TurnSeen {
                        outcome: end.status,
                        started: end.started_at_ms.is_some(),
                        ended_at_ms: end.ended_at_ms,
                        ..TurnSeen::default()
                    }))
                };
                actor.goals().look(
                    &plan_id,
                    &mut Seen {
                        now_ms: now,
                        session: &self.setup.record.session,
                        native_session: status.backend_session.as_deref().unwrap_or(""),
                        busy,
                        rested: rested.as_ref(),
                        job: &|id| jobs.get(id),
                        wake: &wake,
                        token_hex: &mut ids::hex,
                    },
                )
            };
            match looked {
                Looked::Nothing => {}
                Looked::Noted(change) => outs.push(actor.keep(&kept_goal(&change), now)?),
                Looked::Wake {
                    change,
                    request_id,
                    prompt,
                } => {
                    let message = Message {
                        id: wake_message_id(&request_id),
                        text: prompt,
                        origin: Origin::Trigger {
                            name: "automation".to_string(),
                        },
                        trace_id: Some(request_id),
                        sender: None,
                        client: None,
                        ..Message::default()
                    };
                    // Left for the agent, as the Python Host leaves it: it goes through the
                    // queue, where an app shows it while it waits. A hold that was placed
                    // before does not hold it: a goal that is being worked was resumed or made
                    // after the last Stop.
                    let woken = actor.keep_with(
                        &kept_goal(&change),
                        &message,
                        Admission::Later,
                        &clarp_actor::Marks::default(),
                        now,
                    )?;
                    outs.push(woken.1);
                }
            }
        }
        for out in outs {
            self.after(out);
        }
        Ok(())
    }

    pub(super) fn check_jobs(&mut self) -> Result<(), ActorError> {
        let checked = Instant::now();
        let now = self.now_ms();
        let (seen_at, seen_ms) = self.clock_seen;
        let passed_here = i64::try_from(checked.duration_since(seen_at).as_millis()).unwrap_or(0);
        let slept = (now - seen_ms) - passed_here > CLOCK_JUMP_MS;
        self.clock_seen = (checked, now);
        self.jobs_checked = checked;
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        if slept {
            // What was not heard while the machine slept says nothing about the workers.
            actor.jobs_heard_at(now);
            return Ok(());
        }
        let alive = |worker: &JobWorker| process::is_alive(worker.pid, &worker.start_token);
        let overdue = actor
            .jobs()
            .overdue(now, JOB_STALE_AFTER_MS, JOB_LOST_AFTER_MS, &alive);
        let mut all = Outputs::default();
        for command in overdue {
            let (_, out) = actor.job(command, now, || self.setup.revisions.next(now))?;
            all.changed.jobs |= out.changed.jobs;
        }
        self.after(all);
        Ok(())
    }

    /// The newest row of the conversation that a list of chats shows, as the actor has it
    /// now: the newest thing someone said, not a tool call and nothing automated.
    pub(super) fn newest_row(&self, which: Which) -> Option<Versioned> {
        let actor = self.actor.as_ref()?;
        // Nearly always it is the newest row itself. Otherwise look back, as far as the
        // Python Host does. Also into a conversation that ended when the agent was started
        // again: what it last said is shown of it until it says something new.
        let newest = actor
            .tail_of_any(1, which)
            .ok()?
            .entries
            .into_iter()
            .last()?;
        if wire::previewed(&newest) {
            return Some(newest);
        }
        // Audit rows and empty-text tool/status steps inside long turns (e.g. 90+ tool calls)
        // must not exhaust the 50-row lookback and drop the chat back to `created_at_ms`.
        const MAX_SCAN_ROWS: usize = 2_048;
        let mut limit = 64;
        loop {
            let page = actor.tail_of_any(limit, which).ok()?;
            let mut ordinary = 0;
            let mut scanned = 0;
            for row in page.entries.into_iter().rev() {
                if wire::previewed(&row) {
                    return Some(row);
                }
                scanned += 1;
                if scanned >= MAX_SCAN_ROWS {
                    return None;
                }
                let is_turn_step = matches!(
                    &row.entry,
                    Entry::Tool(_) | Entry::TurnEnd(_) | Entry::Commentary(_)
                ) || matches!(&row.entry, Entry::Reply(reply) if reply.text.is_empty())
                    || matches!(
                        &row.entry,
                        Entry::Notice(n) if n.code == clarp_kernel::conversation::Notice::TRANSIT
                    );
                if !is_turn_step {
                    ordinary += 1;
                    if ordinary >= 50 {
                        return None;
                    }
                }
            }
            if !page.has_more || limit >= MAX_SCAN_ROWS {
                return None;
            }
            limit = limit.saturating_mul(2).min(MAX_SCAN_ROWS);
        }
    }

    pub(super) fn update_previews(&mut self) {
        const HIDDEN_PREVIEW_ROWS: usize = 200;

        self.newest = self.newest_row(Which::All);
        let Some(newest) = &self.newest else {
            self.listed_preview = None;
            self.visible_previews = Default::default();
            return;
        };
        self.listed_preview = if clarp_kernel::artifacts::forms::is_answer_row(newest.entry.id()) {
            self.newest_row(Which::chat(true))
        } else {
            Some(newest.clone())
        };
        self.visible_previews = self
            .actor
            .as_ref()
            .filter(|actor| actor.profile().hides_coordination)
            .and_then(|actor| {
                actor
                    .visible_previews(
                        |entry| {
                            !clarp_kernel::artifacts::forms::is_answer_row(entry.id())
                                && wire::previewed_entry(entry)
                        },
                        HIDDEN_PREVIEW_ROWS,
                    )
                    .ok()
            })
            .unwrap_or_default();
    }

    /// How the last turn ended, as the log has it.
    pub(super) fn last_end(&self) -> Option<TurnEnd> {
        let actor = self.actor.as_ref()?;
        if actor.status().head_revision == 0 {
            return None;
        }
        actor.last_end().ok()?
    }

    /// What the agent last finished for its user, as the log has it and as the agent is
    /// now named: nothing where the user or the Oracle wrote to it since, where the user
    /// was told of nothing, or where it is too long ago for anyone to be shown it.
    pub(super) fn last_finished(&self) -> Option<Arc<Value>> {
        let actor = self.actor.as_ref()?;
        let status = actor.status();
        if status.head_revision == 0 {
            return None;
        }
        let since = self.now_ms() - attention::FINISHED_SHOWN_FOR_MS;
        let (asked, answer) = actor
            .last_finished_for(attention::for_the_user, since)
            .ok()??;
        let finished = wire::finished(&self.setup.record, &status, &asked, &answer);
        finished.map(Arc::new)
    }

    pub(super) fn check_stall(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        if let Some(actor) = self.actor.as_mut() {
            // A receipt may be waiting in the mailbox while output is already on disk.
            let out = actor.spool_changed(now)?;
            self.after(out);
        }
        Ok(())
    }

    pub(super) fn refresh_stall(&mut self) -> bool {
        let now = self.now_ms();
        let Some(actor) = &self.actor else {
            return false;
        };
        let stall = actor.running_silence_since().and_then(|quiet| {
            let queue = actor.queue_state();
            if self.stall.queue_revision != Some(queue.revision) {
                let waiting = actor.queue().ok()?;
                self.stall.oldest_user = waiting
                    .iter()
                    .filter(|row| {
                        row.status != clarp_actor::QueueItemStatus::Started
                            && clarp_kernel::experience::is_user_wait(
                                &row.origin,
                                &row.client_id,
                                row.sender_agent_id.is_some(),
                            )
                    })
                    .map(|row| row.accepted_at_ms)
                    .min();
                self.stall.queue_revision = Some(queue.revision);
            }
            let oldest = self.stall.oldest_user?;
            let at = quiet.saturating_add(self.setup.stalled_turn_ms).max(oldest);
            Some((quiet, at))
        });
        self.stall.due = stall.map(|(_, at)| at).filter(|at| *at > now);
        let since = stall.filter(|(_, at)| *at <= now).map(|(quiet, _)| quiet);
        std::mem::replace(&mut self.stall.since, since) != since
    }
}
