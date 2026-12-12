use super::super::*;

impl Worker {
    /// Carries out an action that neither a terminal nor the account pool holds back.
    pub(in crate::agent) fn carry_out_now(&mut self, action: Action) {
        // Recheck at launch, including older agents, retries and queued work after revocation.
        if let Action::Launch(order) | Action::Fork(order) = &action
            && self.setup.record.backend != clarp_backend::gateway::ID
            && self.setup.org.gateway(&self.setup.gateway).profiles_only()
        {
            tell(
                &self.tx,
                order.turn,
                order.attempt,
                Told::Failed("managed_profile_required".into()),
            );
            return;
        }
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
            // Native Rust `gateway` turns run directly over HTTP SSE without spawning a CLI shim.
            Action::Stop { turn, .. } if self.setup.record.backend == clarp_backend::gateway::ID => {
                if let Some(cancel) = self.gateway_cancels.remove(&turn) {
                    cancel.store(true, std::sync::atomic::Ordering::Release);
                }
                return;
            }
            Action::Launch(order) if self.setup.record.backend == clarp_backend::gateway::ID => {
                let bundle = self.setup.org.bundle();
                let effective = self
                    .setup
                    .org
                    .gateway_for_bundle(&self.setup.gateway, bundle.as_ref());
                let org_url = self.setup.org_url.clone();
                let clock = self.setup.clock.clone();
                let tx = self.tx.clone();
                let (turn, attempt) = (order.turn, order.attempt);
                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                self.gateway_cancels.insert(turn, cancel.clone());
                let spawned = std::thread::Builder::new()
                    .name(format!("gateway-{}", turn.0))
                    .spawn(move || {
                        crate::lane::gateway::run_spool_turn(
                            &order,
                            &effective,
                            bundle.as_ref(),
                            org_url.as_deref(),
                            &clock,
                            &cancel,
                            &|told| tell(&tx, turn, attempt, told),
                        );
                    });
                if let Err(error) = spawned {
                    self.gateway_cancels.remove(&turn);
                    tell(
                        &self.tx,
                        turn,
                        attempt,
                        Told::Failed(format!("could not spawn gateway thread: {error}")),
                    );
                }
                return;
            }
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

}
