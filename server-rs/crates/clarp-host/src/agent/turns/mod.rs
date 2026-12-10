//! Turns: what the actor decided is carried out (launches, forks, follow-ups, retries).

use super::*;

impl Worker {
    /// Whether a turn's tool may run now: a turn starts or runs, and its launch does not wait
    /// for a terminal already open. A turn between two attempts has no tool running, and its
    /// next attempt waits for the terminal as any launch does.
    pub(super) fn turn_runs(&self) -> bool {
        self.behind_terminal.is_none()
            && self.actor.as_ref().is_some_and(|actor| {
                actor
                    .status()
                    .live
                    .is_some_and(|live| live.parked.is_none())
            })
    }

    /// A terminal on the agent's own tool was opened, or closed. When one is closed, the
    /// launch that waited is carried out by the way of any launch: where another terminal
    /// is still open it waits again.
    pub(super) fn terminal(&mut self, open: bool) -> Result<(), ActorError> {
        if self.setup.record.backend == "claude"
            && ((open && self.terminals == 0) || (!open && self.terminals == 1))
        {
            let now = self.now_ms();
            if let Some(actor) = self.actor.as_mut()
                && let Some(native) = actor.helper_context().1.map(str::to_owned)
            {
                actor.provider_terminal(&native, open, now)?;
                self.publish_view();
            }
        }
        if open {
            // The terminal resumes the conversation itself: a lane kept for it leaves first.
            if self.terminals == 0 {
                self.end_claude_lane();
                self.end_muse_lane();
            }
            self.terminals += 1;
            return Ok(());
        }
        self.terminals = self.terminals.saturating_sub(1);
        if let Some(order) = self.behind_terminal.take() {
            self.carry_out(Action::Launch(order));
        }
        Ok(())
    }

    /// Starts the next attempt of a turn whose wait is over.
    pub(super) fn retry_turn(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let out = actor.retry_due(now)?;
        self.after(out);
        Ok(())
    }

    /// Stops the process of a turn that is over and runs on too long, or goes on without it.
    pub(super) fn end_lingering(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let out = actor.linger_due(now)?;
        self.after(out);
        Ok(())
    }

    /// Does what the actor decided, and tells the clients what changed.
    pub(super) fn after(&mut self, mut out: Outputs) {
        let cut_short = out.cut_short.take();
        // What the agent passed through while its tool's output was read is told before the
        // state at the end.
        self.passed = std::mem::take(&mut out.passed);
        // The agent's conversation with its tool was carried over into a new one: its goals
        // are bound to that conversation and follow it, each with the artifact it is shown as.
        for (from, to) in std::mem::take(&mut out.carried) {
            let now = self.now_ms();
            let Some(actor) = self.actor.as_mut() else {
                break;
            };
            let moved = with_goals(actor, now, |book, _| book.carried(&from, &to, CARRIED, now));
            for change in &moved {
                match keep_goal(
                    actor,
                    &self.setup.record,
                    change,
                    None,
                    clarp_kernel::goals::ledger::Author::System,
                    now,
                ) {
                    Ok(kept) => {
                        out.changed.goals |= kept.changed.goals;
                        out.changed.artifacts |= kept.changed.artifacts;
                    }
                    Err(error) => eprintln!(
                        "clarp-host: agent {}: a goal did not follow its conversation: {error}",
                        self.setup.record.session
                    ),
                }
            }
        }
        if out.damaged_lines > 0 {
            eprintln!(
                "clarp-host: agent {}: {} damaged line(s) in a spool were passed over",
                self.setup.record.session, out.damaged_lines
            );
        }
        for action in out.actions {
            self.carry_out(action);
        }
        // The pool of the tool's accounts is told when the turn it knows is over.
        if let (Some(pool), Some(turn)) = (self.setup.pool(), self.pooled) {
            let live = self.actor.as_ref().and_then(|actor| actor.status().live);
            if live.map(|live| live.turn) != Some(turn) {
                pool.over(&self.setup.record.agent_id, turn);
                self.pooled = None;
                self.held = None;
            }
        }
        // The books are published before anything is told of them, and before whoever
        // asked for the change is answered.
        if out.changed.goals || out.changed.artifacts || out.changed.media {
            let prior = self.books.clone();
            self.refresh_books(out.changed.media);
            self.publish_view();
            if out.changed.goals {
                let record = &self.setup.record;
                let now = self.now_ms();
                for plan in self.books.goals.plans() {
                    if prior
                        .goals
                        .plan(&plan.plan_id)
                        .is_none_or(|old| old.revision != plan.revision)
                    {
                        self.setup.hub.publish(
                            json!({
                                "type": "task-plan-updated",
                                "session": record.session,
                                "agent_id": record.agent_id,
                                "plan_id": plan.plan_id,
                                "revision": plan.revision,
                            }),
                            now,
                        );
                    }
                }
            }
        }
        if out.changed.artifacts {
            self.tell_artifacts();
        }
        // What the agent says aloud is published before the one that speaks is told of it.
        if out.changed.speech {
            if self.read_speech() {
                self.publish_view();
            }
            self.setup.speaks.wake(&self.setup.record.agent_id);
        }
        self.tell_deliveries();
        self.show(out.changed, &out.joined_reads);
        // A turn cut short by a restart or external kill without answering leaves one automated
        // note naming the turn's own message and every message read into it (issue #863).
        if let Some(cut) = cut_short {
            let now = self.now_ms();
            let marks = clarp_actor::Marks {
                coordination: cut.coordination,
                ..clarp_actor::Marks::default()
            };
            let result = self.actor.as_mut().map(|actor| {
                actor.send_marked(&cut.note, Admission::Background, None, &marks, now)
            });
            match result {
                Some(Ok(Ok((_, noted)))) => self.after(noted),
                Some(Ok(Err(_))) | None => {}
                Some(Err(error)) => eprintln!(
                    "clarp-host: agent {}: the note to take up a cut-short turn was not left: {error}",
                    self.setup.record.session
                ),
            }
        }
    }

    /// A user send's delivery moved (fenced by the user's Stop, or handed over): the apps are
    /// told which, by its id alone, and read what it is from the log.
    pub(super) fn tell_deliveries(&mut self) {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return;
        };
        match actor.take_deliveries(now) {
            Ok(told) => {
                let record = &self.setup.record;
                for message_id in told {
                    let hint = wire::delivery_updated(record, &message_id);
                    self.setup.hub.publish(hint, now);
                }
            }
            Err(error) => eprintln!(
                "clarp-host: agent {}: the delivery of its sends was not read: {error}",
                self.setup.record.session
            ),
        }
    }

    /// Where the background tasks of the agent's Claude conversation pass from the process that
    /// ran before to this attempt's: a new process starts. A lane's turns after its first run in
    /// the same process, and record none.
    pub(super) fn provider_turn_boundary(
        &mut self,
        turn: TurnId,
        attempt: u32,
    ) -> Result<(), String> {
        let at = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let native = actor
            .helper_context()
            .1
            .unwrap_or(&self.setup.profile.conversation_id)
            .to_owned();
        let root = crate::past::projects(&crate::config::home());
        crate::helper_source::boundary(&root, &self.setup.record.cwd, &native)
            .map_err(|e| e.to_string())
            .and_then(|identity| {
                actor
                    .provider_boundary(
                        &native,
                        Some(clarp_kernel::provider_tasks::Attempt {
                            turn: turn.0,
                            attempt,
                        }),
                        identity,
                        at,
                    )
                    .map_err(|e| e.to_string())
            })
    }

    /// Each turn has a thread of its own for as long as its shim lives. It does the waiting, so
    /// the agent's thread never does.
    pub(super) fn carry_out(&mut self, action: Action) {
        let action = match action {
            // No turn's tool is started while a terminal is open on the same tool: the
            // launch waits until the terminal is closed.
            Action::Launch(order) if self.terminals > 0 => {
                self.behind_terminal = Some(order);
                return;
            }
            // A turn whose launch waits for a terminal has no shim to stop: it is gone at
            // once.
            Action::Stop { turn, .. }
                if self
                    .behind_terminal
                    .as_ref()
                    .is_some_and(|order| order.turn == turn) =>
            {
                let attempt = self.behind_terminal.take().map_or(1, |order| order.attempt);
                tell(&self.tx, turn, attempt, Told::Gone);
                return;
            }
            other => other,
        };
        let action = match action {
            // An attempt of a turn is about to be launched: the pool of the tool's accounts
            // says whether it has to wait for an account instead. One that does is launched
            // when the pool takes the turn up.
            Action::Launch(order) if self.setup.pool().is_some() => {
                let now = self.now_ms();
                let model = self.actor.as_ref().and_then(|actor| actor.turn_model());
                let waits = self.setup.pool().is_some_and(|pool| {
                    let model = model.as_deref().unwrap_or("");
                    pool.starting(&self.setup.record.agent_id, order.turn, model)
                });
                self.pooled = Some(order.turn);
                if waits {
                    if let Some(actor) = self.actor.as_mut() {
                        actor.held_for_an_account(true, now);
                    }
                    self.held = Some(order);
                    return;
                }
                if let (Some(pool), Some(actor)) = (self.setup.pool(), self.actor.as_mut()) {
                    actor.pooled(pool.of(
                        &self.setup.record.agent_id,
                        Some((order.turn, order.attempt)),
                    ));
                }
                Action::Launch(order)
            }
            // A turn that ran on while the Host was down is the pool's as well. Where the
            // pool says it has to wait (a recovery was under way), it is stopped for its
            // account like any turn that runs when one begins.
            Action::Follow {
                turn,
                attempt,
                socket,
            } if self.setup.pool().is_some() => {
                let model = self.actor.as_ref().and_then(|actor| actor.turn_model());
                let waits = self.setup.pool().is_some_and(|pool| {
                    let model = model.as_deref().unwrap_or("");
                    pool.starting(&self.setup.record.agent_id, turn, model)
                });
                self.pooled = Some(turn);
                if waits {
                    let _ = self.tx.send(Ask::AccountStop);
                }
                Action::Follow {
                    turn,
                    attempt,
                    socket,
                }
            }
            // A turn whose launch is held has no shim to stop: it is gone at once.
            Action::Stop { turn, .. }
                if self.held.as_ref().is_some_and(|order| order.turn == turn) =>
            {
                let attempt = self.held.take().map_or(1, |order| order.attempt);
                tell(&self.tx, turn, attempt, Told::Gone);
                return;
            }
            other => other,
        };
        self.carry_out_now(action);
    }

    /// Whether a shim of this turn may still be starting, by when its spool was last written:
    /// that attempt's, or any attempt's of the turn. Reads the files' times only.
    pub(super) fn shim_may_be_starting(&self, turn: TurnId, attempt: Option<u32>) -> bool {
        let Some(actor) = self.actor.as_ref() else {
            return false;
        };
        let profile = actor.profile();
        let spools = match attempt {
            Some(attempt) => vec![profile.spool_path_of(turn, attempt)],
            None => profile
                .spool_path(turn)
                .parent()
                .map(|dir| launcher::spools_of(dir, turn))
                .unwrap_or_default(),
        };
        launcher::may_be_starting(&spools)
    }

    /// Starts a turn of the agent's conversation fork: with the agent's own tool settings, so
    /// that it reads what the provider cached for the agent's session, and as one of the
    /// agent's turns for its tools. Nothing waits for an account, a terminal or a permit: the
    /// fork's message is the agent's own again if it cannot start.
    pub(super) fn launch_fork(
        &mut self,
        mut order: clarp_actor::ShimOrder,
        tx: mpsc::Sender<Ask>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        if let Some(settings) = self
            .setup
            .launcher
            .claude_settings(&self.setup.record.agent_id)
        {
            // Into the fork's own settings, which carry its edit guard: one `--settings`.
            crate::conversation_forks::add_settings(&mut order.args, &settings);
        }
        if let Some(token) = self
            .setup
            .turns
            .token(&self.setup.record.agent_id, order.turn.0)
        {
            order
                .env
                .push((crate::turn_identity::TURN_ENV.to_string(), token));
        }
        let launcher = self.setup.launcher.clone();
        let pool = self.setup.pool().cloned();
        let (strict, servers) = (self.setup.mcp_strict, self.setup.record.mcp_servers.clone());
        let (turn, attempt) = (order.turn, order.attempt);
        let starting = self.launches.begin(turn, &order.socket);
        let binding = self.setup.record.binding();
        std::thread::Builder::new()
            .name(format!("fork-{}", turn.0))
            .spawn(move || {
                // The agent's fork runs on the agent's provider, or not at all.
                if let Err(why) = crate::fleet::admitted(&binding) {
                    tell(&tx, turn, attempt, Told::Failed(why));
                    return;
                }
                // Nor in a folder that is gone.
                if let Some(why) = clarp_spool::folder_gone(&order.cwd) {
                    tell(&tx, turn, attempt, Told::Failed(why));
                    return;
                }
                if let Some(pool) = pool {
                    pool.guard_turn(&mut order);
                }
                let _mcp = crate::mcp::configure(&mut order, strict, servers.as_deref());
                launcher
                    .launch_and_follow(&order, &starting, &|told| tell(&tx, turn, attempt, told));
            })
    }

    pub(super) fn write_followup(&mut self, socket: PathBuf, input: clarp_actor::Steering) {
        if self.followups.is_none() {
            let (send, receive) = mpsc::channel::<(PathBuf, clarp_actor::Steering)>();
            if let Err(error) = std::thread::Builder::new()
                .name("follow-up-input".to_string())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    for (socket, input) in receive {
                        runtime.block_on(launcher::steer(&socket, input));
                    }
                })
            {
                eprintln!("clarp-host: follow-up input thread could not be started: {error}");
                return;
            }
            self.followups = Some(send);
        }
        if let Some(send) = &self.followups {
            let _ = send.send((socket, input));
        }
    }
}

mod carry_out;
