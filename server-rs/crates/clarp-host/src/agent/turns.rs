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

    /// Carries out an action that neither a terminal nor the account pool holds back.
    pub(super) fn carry_out_now(&mut self, action: Action) {
        if matches!(action, Action::Launch(_) | Action::Fork(_)) {
            self.opencode_store();
        }
        // A turn the owner sent, by himself or through the Oracle, makes this agent's lanes his
        // for a while: they keep their place ahead of the agents' own (the owner's rule of
        // 25 Nov 2026). The while counts again from the turn's end.
        if matches!(action, Action::Launch(_))
            && self
                .actor
                .as_ref()
                .and_then(|actor| actor.status().live)
                .is_some_and(|live| live.origin.is_user_send())
        {
            crate::lane::mark_owners_turn(&self.setup.profile.run_dir, &self.setup.record.agent_id);
        }
        let action = match action {
            // Who holds a Muse agent's session next is decided on this thread: while its lane
            // takes the session, a launch waits for the take, and a Stop ends it where it waits.
            Action::Stop { turn, .. } if self.muse_stopped_waiting(turn) => return,
            Action::Launch(order) => match self.muse_holds(order) {
                Some(order) => Action::Launch(order),
                None => return,
            },
            other => other,
        };
        let action = match action {
            // An opening turn keeps its own gated launch.
            Action::Launch(order)
                if self.native.owns()
                    || (self.setup.record.backend == "codex"
                        && self.chat_lane()
                        && order.opening.is_none()
                        && self.codex_bypass != Some((order.turn, order.attempt))) =>
            {
                self.launch_on_native_lane(order);
                return;
            }
            // A Claude turn runs on the agent's kept Claude Code, where one is there for it.
            Action::Launch(order) if self.claude_lane_turn(&order) => {
                self.launch_on_claude_lane(order);
                return;
            }
            // A Muse chat turn runs on the agent's kept `muse serve`, where one holds its session.
            Action::Launch(order) if self.muse_lane_turn(&order) => {
                self.launch_on_muse_lane(order);
                return;
            }
            // An OpenCode turn runs on the agent's kept server when it is ready now.
            Action::Launch(order) if order.opening.is_none() && self.opencode_lane() => {
                match self.opencode_on_lane(order) {
                    Some(order) => Action::Launch(order),
                    None => return,
                }
            }
            other => other,
        };
        let tx = self.tx.clone();
        // A turn of a tool that steers on a lane, launched in a process of its own: it takes
        // no steered words (feature `send_while_busy`).
        if let Action::Launch(order) = &action
            && self.setup.backend.steers() == clarp_backend::Steers::Words
        {
            self.exec_turn = Some(order.turn);
        }
        let spawned = match action {
            Action::Launch(mut order) => {
                if self.setup.record.backend == "codex"
                    && let Some(thread) = self
                        .actor
                        .as_ref()
                        .and_then(|actor| actor.status().backend_session)
                    && let Err(error) = crate::lane::guard_exec(
                        &mut order,
                        &crate::lane::codex::locks(&self.setup.profile.run_dir),
                        &thread,
                        self.setup.launcher.shim(),
                    )
                {
                    tell(
                        &tx,
                        order.turn,
                        order.attempt,
                        Told::Failed(error.to_string()),
                    );
                    return;
                }
                // An OpenCode turn on its own server holds its session's lock shared, so the
                // agent's lane never takes the session while this server may write it.
                let opencode = self.opencode_beside(&order);
                let opencode_session = opencode
                    .as_ref()
                    .and_then(|_| crate::lane::opencode::Words::of(&order).ok())
                    .map(|words| words.session)
                    .filter(|session| !session.is_empty());
                if let Some(session) = &opencode_session
                    && let Err(error) = crate::lane::guard_exec(
                        &mut order,
                        &crate::lane::opencode::locks(&self.setup.profile.run_dir),
                        session,
                        self.setup.launcher.shim(),
                    )
                {
                    tell(
                        &tx,
                        order.turn,
                        order.attempt,
                        Told::Failed(error.to_string()),
                    );
                    return;
                }
                if self.setup.record.backend == "claude" {
                    if let Some(settings) = self
                        .setup
                        .launcher
                        .claude_settings(&self.setup.record.agent_id)
                    {
                        // Joined with what the turn has already (the edit guard of a turn
                        // that only reads), as a fork's are.
                        crate::conversation_forks::add_settings(&mut order.args, &settings);
                    }
                    if let Err(why) = self.provider_turn_boundary(order.turn, order.attempt) {
                        tell(
                            &tx,
                            order.turn,
                            order.attempt,
                            Told::Failed(format!("could not record provider turn boundary: {why}")),
                        );
                        return;
                    }
                }
                let pool = self.setup.pool().cloned();
                // Whose turn this is: a Clarp tool of the turn that presents its token is known
                // to be this agent's. Nothing is written for it.
                let agent_id = &self.setup.record.agent_id;
                if let Some(token) = self.setup.turns.token(agent_id, order.turn.0) {
                    let named = crate::turn_identity::TURN_ENV.to_string();
                    order.env.push((named, token));
                }
                let launcher = self.setup.launcher.clone();
                let opening_gate = self.setup.opening_gate.clone();
                let versions = self.setup.versions.clone();
                let runtime = self.setup.runtime.clone();
                let (turn, attempt) = (order.turn, order.attempt);
                let starting = self.launches.begin(turn, &order.socket);
                // The turn's tool is started anew, with no lane: counted for the apps.
                self.setup.cold_starts.started(&self.setup.record.backend);
                // A lane left from when chat turns ran on it, or from before the agent moved to
                // another tool, holds the thread: it leaves first, once idle.
                let lane = self.lane();
                // A Muse lane that holds the session leaves before exec runs it, and one starts
                // beside the turn to take the session after it.
                let muse = self.muse_beside(&order);
                let claude_mcp = (self.setup.record.backend == "claude")
                    .then(|| (self.setup.mcp_strict, self.setup.record.mcp_servers.clone()));
                // While the owner runs Claude turns on kept processes, this turn's process takes
                // its conversation's lock shared, and the agent's lane is started once it is
                // gone, for the next turn.
                let claude_lane = (self.setup.record.backend == "claude" && self.chat_lane())
                    .then(|| self.claude_lane_start());
                // A Claude lane left from when the switch was on leaves before this turn too.
                let claude_kept =
                    (self.setup.record.backend == "claude").then(|| self.claude_lane());
                let claude_run = (self.setup.record.backend == "claude")
                    .then(|| self.setup.profile.run_dir.clone());
                let claude_agent_id = self.setup.record.agent_id.clone();
                let binding = self.setup.record.binding();
                std::thread::Builder::new()
                    .name(format!("turn-{}", turn.0))
                    .spawn(move || {
                        // An agent bound to a provider of its own starts no Codex whose home
                        // would run it on another: refused before anything starts, and the
                        // turn ends as a provider mismatch.
                        if let Err(why) = crate::fleet::admitted(&binding) {
                            tell(&tx, turn, attempt, Told::Failed(why));
                            return;
                        }
                        // An agent whose folder is gone starts nothing, and is told so:
                        // started in it, the tool would fail with words that name only its
                        // program (issue 758). A call's opening keeps its own gated rule: it
                        // tries again a few times, each a growing pause apart, and its gate
                        // holds what was claimed (issue 769).
                        if order.opening.is_none()
                            && let Some(why) = clarp_spool::folder_gone(&order.cwd)
                        {
                            tell(&tx, turn, attempt, Told::Failed(why));
                            return;
                        }
                        // Retired as a turn's must be (issue 861): this turn will write the
                        // conversation, so it never runs beside a lane that holds it.
                        let _ = lane.endpoint().retire_for_a_turn();
                        let claude_held = claude_kept.as_ref().map(|kept| kept.hold());
                        let claude_guard = claude_held.as_deref().map(crate::lane::claude::held);
                        if let Some(kept) = &claude_kept {
                            match kept.endpoint().retire_for_a_turn() {
                                Ok(true) => {}
                                Ok(false) => {
                                    tell(
                                        &tx,
                                        turn,
                                        attempt,
                                        Told::Failed(
                                            "the Claude lane has not released the conversation yet"
                                                .into(),
                                        ),
                                    );
                                    return;
                                }
                                Err(error) => {
                                    tell(&tx, turn, attempt, Told::Failed(error.to_string()));
                                    return;
                                }
                            }
                        }
                        // A Muse lane that holds the session lets go first, within its bound; the
                        // lane for the next turn starts beside this one, which does not wait for it.
                        let muse_warming = match &muse {
                            Some(muse) => {
                                if let Err(why) = muse.make_way() {
                                    tell(&tx, turn, attempt, Told::Failed(why));
                                    return;
                                }
                                muse.warm(&launcher)
                            }
                            None => None,
                        };
                        runtime.block_on(launcher::gate_steering(&mut order, &versions));
                        // What a lane for the next turn is started with: this turn's order as
                        // its process would be started, before it is wrapped for it.
                        let warm = claude_lane
                            .zip(claude_mcp.clone())
                            .and_then(|(start, mcp)| {
                                let fit = crate::lane::claude::fits(&order, &mcp)?;
                                Some((start, order.clone(), fit, mcp))
                            });
                        if let Some(pool) = pool {
                            pool.guard_turn(&mut order);
                        }
                        // Every non-fork per-turn Claude launch holds its per-agent session lock
                        // exclusively so two turns of the same agent can never write or fork the
                        // same session concurrently (issue #1003). When the chat lane is enabled,
                        // it also holds the lane's shared session lock.
                        if let Some(run) = &claude_run
                            && let Some(session) =
                                crate::lane::claude::session_name(&order).map(str::to_owned)
                            && let Err(error) = crate::lane::claude::guard_agent_session(
                                &mut order,
                                run,
                                &claude_agent_id,
                                &session,
                            )
                        {
                            tell(&tx, turn, attempt, Told::Failed(error.to_string()));
                            return;
                        }
                        if let Some((start, _, fit, _)) = &warm
                            && let Err(error) = crate::lane::claude::guard_turn(
                                &mut order,
                                &start.run,
                                &fit.session,
                            )
                        {
                            tell(&tx, turn, attempt, Told::Failed(error.to_string()));
                            return;
                        }
                        drop(claude_guard);
                        let _mcp = claude_mcp.and_then(|(strict, servers)| {
                            crate::mcp::configure(&mut order, strict, servers.as_deref())
                        });
                        if let Some(opening) = order.opening.as_deref() {
                            let (id, trace) = (opening.id.as_str(), opening.trace.as_str());
                            use crate::launcher::Launched;
                            use clarp_kernel::launch_refused::{self, Next};
                            use clarp_kernel::rings::opening::Gate as Phase;
                            // The tries that could not start a shim, this attempt.
                            let mut refused = 0;
                            loop {
                                if !opening_gate.ask(Phase::Claim, opening, attempt)
                                    || !opening_gate.ask(Phase::Parked, opening, attempt)
                                {
                                    tell(
                                        &tx,
                                        turn,
                                        attempt,
                                        Told::Failed("call opening is no longer authorized".into()),
                                    );
                                    return;
                                }
                                if !launch_permitted(&tx, turn, attempt) {
                                    return;
                                }
                                match launcher.launch(&order, &starting) {
                                    // Stopped before anything was started: the opening
                                    // was never sent, and the turn is gone at once.
                                    Launched::Stopped => {
                                        let _ = opening_gate.ask(
                                            Phase::ReleaseUnsent,
                                            opening,
                                            attempt,
                                        );
                                        tell(&tx, turn, attempt, Told::Gone);
                                        return;
                                    }
                                    Launched::NoShim(reason) => {
                                        if !opening_gate.ask(Phase::ReleaseUnsent, opening, attempt)
                                        {
                                            tell(&tx, turn, attempt, Told::Failed(reason));
                                            return;
                                        }
                                        refused += 1;
                                        match launch_refused::after_opening_refused(refused) {
                                            Next::Wait { ms } => {
                                                std::thread::sleep(Duration::from_millis(
                                                    u64::try_from(ms).unwrap_or(0),
                                                ))
                                            }
                                            Next::End => {
                                                let gave_up = Told::OpeningGaveUp {
                                                    tries: refused,
                                                    reason,
                                                };
                                                tell(&tx, turn, attempt, gave_up);
                                                return;
                                            }
                                        }
                                    }
                                    Launched::Failed(_) => {
                                        opening_gate.failed(id, trace);
                                        tell(&tx, turn, attempt, Told::Gone);
                                        return;
                                    }
                                    Launched::SaidWhy => {
                                        // The actor parks from the synced SpawnFailed record.
                                        // Its next attempt presents that proof to the gate.
                                        tell(&tx, turn, attempt, Told::SpoolChanged);
                                        return;
                                    }
                                    Launched::TurnTaken => {
                                        crate::launcher::follow(&order.socket, &|told| {
                                            tell(&tx, turn, attempt, told)
                                        });
                                        return;
                                    }
                                    Launched::Ready(mut child) => {
                                        crate::launcher::follow(&order.socket, &|told| {
                                            tell(&tx, turn, attempt, told)
                                        });
                                        let _ = child.wait();
                                        return;
                                    }
                                }
                            }
                        }
                        if let Some(opencode) = opencode {
                            let session = opencode_session.unwrap_or_default();
                            opencode.make_way(&session);
                            opencode.start(session);
                        }
                        if launch_permitted(&tx, turn, attempt) {
                            launcher.launch_and_follow(&order, &starting, &|told| {
                                tell(&tx, turn, attempt, told)
                            });
                            // The turn's process is gone: the lane takes the conversation.
                            if let Some((start, lane_order, fit, mcp)) = warm {
                                start.warm(&launcher, &lane_order, &fit, &mcp);
                            }
                        }
                        // Exec's process is gone: the agent's thread decides whether the lane takes
                        // the session.
                        if let Some(muse) = &muse {
                            muse.after(muse_warming);
                        }
                    })
            }
            // A turn this Host did not launch, whose shim ran on while the Host was away. One
            // whose spool was written a moment ago may have a shim that has not begun to listen
            // yet: it is waited for (issue 728).
            Action::Follow {
                turn,
                attempt,
                socket,
            } => {
                let starting = self.shim_may_be_starting(turn, Some(attempt));
                std::thread::Builder::new()
                    .name(format!("turn-{}", turn.0))
                    .spawn(move || {
                        launcher::follow_rejoined(&socket, starting, &|told| {
                            tell(&tx, turn, attempt, told)
                        })
                    })
            }
            // The process of a turn that is over for the user, which ran on while the Host was
            // away: followed until it is gone, so that the next launch waits for it. It is no
            // turn of the pool's any more.
            Action::FollowExit {
                turn,
                attempt,
                socket,
            } => {
                let starting = self.shim_may_be_starting(turn, Some(attempt));
                std::thread::Builder::new()
                    .name(format!("exit-{}", turn.0))
                    .spawn(move || {
                        launcher::follow_rejoined(&socket, starting, &|told| {
                            tell(&tx, turn, attempt, told)
                        })
                    })
            }
            // A turn whose shim is still starting is stopped by its launch: nothing is started,
            // or the shim is told as soon as it is ready. Any other is told at its socket, once
            // it listens where its shim may still be starting (issue 728).
            Action::Stop {
                turn,
                socket,
                grace_ms,
            } if self.launches.stop(turn, &socket, grace_ms) => return,
            Action::Stop {
                turn,
                socket,
                grace_ms,
            } => {
                let starting = self.shim_may_be_starting(turn, None);
                std::thread::Builder::new()
                    .name("stop".to_string())
                    .spawn(move || launcher::stop_rejoined(&socket, grace_ms, starting))
            }
            Action::Steer { socket, input } => {
                self.write_followup(socket, input);
                return;
            }
            Action::Fork(order) => self.launch_fork(*order, tx),
            // The check can take seconds: it runs on a thread of its own, and its answer
            // comes back as any other. One runs at a time: a check asked for meanwhile is
            // made when it is over, the newest of them only.
            Action::CheckNetwork { turn, attempts } => {
                let checks = self.network_checks.clone();
                if !checks.ask((turn, attempts)) {
                    return;
                }
                let network = self.setup.network.clone();
                let backend = self.setup.record.backend.clone();
                let spawned = std::thread::Builder::new()
                    .name("network".to_string())
                    .spawn({
                        let checks = checks.clone();
                        move || {
                            checks.run(
                                network.as_ref(),
                                &backend,
                                (turn, attempts),
                                |asked, up| {
                                    let (turn, attempts) = asked;
                                    let _ = tx.send(Ask::NetworkChecked { turn, attempts, up });
                                },
                            );
                        }
                    });
                if spawned.is_err() {
                    checks.not_started();
                }
                spawned
            }
            Action::ForkFollow {
                turn,
                attempt,
                socket,
            } => {
                let starting = self.shim_may_be_starting(turn, Some(attempt));
                std::thread::Builder::new()
                    .name(format!("fork-{}", turn.0))
                    .spawn(move || {
                        launcher::follow_rejoined(&socket, starting, &|told| {
                            tell(&tx, turn, attempt, told)
                        })
                    })
            }
        };
        if let Err(error) = spawned {
            eprintln!("clarp-host: a turn's thread could not be started: {error}");
        }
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
