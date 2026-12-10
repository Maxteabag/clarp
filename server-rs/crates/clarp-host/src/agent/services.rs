//! What the thread does beside the turns: speech, artifacts, a change of tool or session,
//! goals, the library and plans.

use super::*;

impl Worker {
    /// Reads the agent's books anew for those who read them without asking the agent. The
    /// files it published are many and are only ever added to: they are read anew when one
    /// was.
    pub(super) fn refresh_books(&mut self, published: bool) {
        if let Some(actor) = &self.actor {
            let media = if published {
                Arc::new(actor.media().clone())
            } else {
                self.books.media.clone()
            };
            self.books = Arc::new(Books {
                artifacts: actor.artifacts().clone(),
                goals: actor.goals().clone(),
                media,
            });
        }
    }

    /// Reads what the agent says aloud anew, for those who read it without asking the
    /// agent. Answers whether it is not as it was last published.
    pub(super) fn read_speech(&mut self) -> bool {
        match &self.actor {
            Some(actor) if *self.speech != *actor.speech() => {
                self.setup
                    .speaks
                    .counted(&self.setup.record.agent_id, actor.speech().lines());
                self.speech = Arc::new(actor.speech().clone());
                true
            }
            _ => false,
        }
    }

    /// Something is asked about what the agent says aloud. What changed is published
    /// before the one who asked is answered: where it looks next, it finds what it was
    /// told.
    pub(super) fn handle_speech<T>(
        &mut self,
        ask: impl FnOnce(&mut Actor, i64) -> Result<T, ActorError>,
        answer: Answer<T>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        match ask(actor, now) {
            Ok(done) => {
                if self.read_speech() {
                    self.publish_view();
                }
                let _ = answer.send(Ok(done));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    pub(super) fn keep_playback_mirror(&mut self) {
        let now = self.now_ms();
        let Some((actor, book)) = self.actor.as_mut().zip(self.playback_to_mirror.as_ref()) else {
            return;
        };
        let agent = &self.setup.record.agent_id;
        let project = |line: &SpokenLine| match book.shown(agent, line) {
            std::borrow::Cow::Owned(copied) => Some(copied),
            std::borrow::Cow::Borrowed(_) => None,
        };
        match actor.mirror_playback(project, now) {
            Ok(false) => {}
            Ok(true) => {
                self.playback_to_mirror = None;
                if self.read_speech() {
                    self.publish_view();
                }
            }
            Err(why) => {
                eprintln!("clarp-host: playback copy failed for {agent}: {why}");
                self.playback_to_mirror = None;
                self.actor = None;
            }
        }
    }

    /// Closes the requests whose time ran out and tells the agent every end that still
    /// waits to be told.
    pub(super) fn settle_requests(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        for out in library::settle(actor, now)? {
            self.after(out);
        }
        Ok(())
    }

    /// Tells the apps of every artifact that is not as they were last told, and how many
    /// requests wait for the user now.
    pub(super) fn tell_artifacts(&mut self) {
        let now = self.now_ms();
        let record = &self.setup.record;
        let mut news = false;
        for artifact in self.books.artifacts.artifacts() {
            let state = told_artifact(artifact);
            if self.artifacts_told.get(&artifact.artifact_id) != Some(&state) {
                self.artifacts_told
                    .insert(artifact.artifact_id.clone(), state);
                let changed = wire::artifact_updated(record, &artifact.artifact_id);
                self.setup.hub.publish(changed, now);
                news = true;
            }
        }
        let in_all = self.count_requests(now);
        if news {
            self.setup.hub.publish(wire::attention_updated(in_all), now);
        }
    }

    /// Says how many of the agent's requests wait for the user, and answers how many wait
    /// in all.
    pub(super) fn count_requests(&self, now: i64) -> usize {
        count_requests_for(&self.setup.record, &self.setup.hub, &self.books, now)
    }

    pub(super) fn request_transit_checkpoint(&self, offer: clarp_actor::takeover::TransitOffer) {
        let backend = self.setup.record.backend.clone();
        let Some(program) = clarp_backend::program(&backend) else {
            return;
        };
        let versions = self.setup.versions.clone();
        let tx = self.tx.clone();
        self.setup.runtime.spawn(async move {
            if !crate::takeover::can_use(&backend, program.into(), &versions).await {
                return;
            }
            let socket = offer.socket.clone();
            let held = tokio::task::spawn_blocking(move || {
                crate::launcher::takeover_request(
                    &socket,
                    clarp_shim::Request::Hold {
                        ms: clarp_shim::HOLD_MOST_MS,
                    },
                )
                .and_then(|reply| reply.held)
            })
            .await;
            if let Ok(Some(held)) = held {
                let _ = tx.send(Ask::TransitCheckpointHeld { offer, held });
            }
        });
    }

    /// Carries the agent's conversation into another tool and goes on with it: in this
    /// thread, so that nothing starts a turn in between. The agent is opened again on the new
    /// tool before anything else is asked of it.
    pub(super) fn handle_change_tool(
        &mut self,
        change: &crate::agent_transit::Change,
        answer: Answer<Result<crate::agent_transit::Changed, crate::agent_transit::Refused>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
            return Ok(());
        };
        if let Err(why) = actor.require_here() {
            let _ = answer.send(Err(unavailable(&why)));
            return Ok(());
        }
        if actor.backend_id() != change.from {
            let refused = crate::agent_transit::Refused::Failed {
                stage: "switching",
                why: "the agent already changed backend".into(),
            };
            let _ = answer.send(Ok(Err(refused)));
            return Ok(());
        }
        let current = change.preserve_selection.then(|| {
            let mut current = change.clone();
            current.model.clone_from(&self.setup.record.model);
            current.effort.clone_from(&self.setup.record.effort);
            current.shown_as.1 = non_empty(&current.model).unwrap_or_else(|| "default".into());
            current
        });
        let change = current.as_ref().unwrap_or(change);
        let Some(backend) = clarp_backend::by_id(&change.backend) else {
            let refused = crate::agent_transit::Refused::Failed {
                stage: "switch",
                why: format!("this Host has no backend named `{}`", change.backend),
            };
            let _ = answer.send(Ok(Err(refused)));
            return Ok(());
        };
        match crate::agent_transit::carry(actor, &self.setup.record, change, now) {
            Ok((Ok(changed), out)) => {
                self.after(out);
                if self.pooled.take().is_some()
                    && let Some(pool) = self.setup.pool()
                {
                    pool.disowned(&self.setup.record.agent_id);
                    self.held = None;
                }
                self.adopt_tool(backend, &change.backend, &change.model, &change.effort);
                let _ = answer.send(Ok(Ok(changed)));
                Ok(())
            }
            Ok((Err(refused), _)) => {
                let _ = answer.send(Ok(Err(refused)));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// The agent runs on another tool from now on, as its log says: it is opened again on it.
    pub(super) fn adopt_tool(
        &mut self,
        backend: Arc<dyn Backend>,
        id: &str,
        model: &str,
        effort: &str,
    ) {
        self.setup.backend = backend;
        self.setup.record.backend = id.to_string();
        self.setup.record.model = model.to_string();
        self.setup.record.effort = effort.to_string();
        self.setup.profile.model = non_empty(model);
        self.setup.profile.effort = non_empty(effort);
        self.setup.profile.told = Some(self.setup.telling.of(&self.setup.record));
        self.actor = None;
    }

    /// Synchronously retires any kept backend lane so a rotated session never reuses an old
    /// backend process or conversation state.
    pub(super) fn retire_kept_lanes_sync(&mut self) {
        match self.setup.record.backend.as_str() {
            "claude" => {
                let lane = self.claude_lane();
                let hold = lane.hold();
                let _held = crate::lane::claude::held(&hold);
                if let Err(error) = lane.retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!("clarp-host: session rotation could not retire Claude lane: {error}");
                }
            }
            "codex" => {
                let lane = self.lane();
                if let Err(error) = lane.endpoint().retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!("clarp-host: session rotation could not retire Codex lane: {error}");
                }
            }
            "muse" => {
                let lane = self.muse_lane();
                if let Err(error) = lane.endpoint().retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!("clarp-host: session rotation could not retire Muse lane: {error}");
                }
            }
            backend if crate::lane::Tool::of(backend) == Some(crate::lane::Tool::OpenCode) => {
                let lane = self.opencode_lane_of();
                if let Err(error) = lane.endpoint().retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!(
                        "clarp-host: session rotation could not retire OpenCode lane: {error}"
                    );
                }
            }
            _ => {}
        }
    }

    /// Rotates `log.db` and turn spools cleanly on the agent's thread, preserving durable contact
    /// books (goals, goal ledger, artifacts, media) and seeding fresh, compacted, or restored rows.
    pub(super) fn handle_rotate_session(
        &mut self,
        new_conversation_id: String,
        seed: SessionSeed,
        answer: Answer<Result<RotatedSession, RotateRefused>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
            return Ok(());
        };
        if let Err(why) = actor.require_here() {
            let _ = answer.send(Err(unavailable(&why)));
            return Ok(());
        }
        let status = actor.status();
        if status.live.is_some()
            || status.queue_depth > 0
            || !status.waiting.is_empty()
            || actor.fork_runs()
            || self.native.owns()
            || self.terminals > 0
            || self.muse.is_busy()
        {
            let _ = answer.send(Ok(Err(RotateRefused::Busy)));
            return Ok(());
        }
        let preserved = match actor.preserved_contact_items() {
            Ok(items) => items,
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                return Err(error);
            }
        };
        self.retire_kept_lanes_sync();
        self.clear_committed_log();
        self.actor = None;
        self.glance.set(None);
        self.glanced_books = None;
        self.glanced = None;
        let dir = self.setup.profile.dir.clone();
        for name in ["log.db", "log.db-wal", "log.db-shm", BOOT_VIEW_FILE] {
            let path = dir.join(name);
            if let Err(err) = std::fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                if let Err(reopen_err) = self.open() {
                    eprintln!(
                        "clarp-host: could not reopen agent after failed rotation: {reopen_err}"
                    );
                }
                let _ = answer.send(Err(Unavailable::new(format!(
                    "could not remove {}: {err}",
                    path.display()
                ))));
                return Ok(());
            }
        }
        let spool_dir = dir.join("spool");
        if let Err(err) = std::fs::remove_dir_all(&spool_dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            if let Err(reopen_err) = self.open() {
                eprintln!("clarp-host: could not reopen agent after failed rotation: {reopen_err}");
            }
            let _ = answer.send(Err(Unavailable::new(format!(
                "could not clear {}: {err}",
                spool_dir.display()
            ))));
            return Ok(());
        }
        self.setup.record.conversation_id = new_conversation_id.clone();
        self.setup.profile.conversation_id = new_conversation_id.clone();
        if !preserved.is_empty() {
            let mut fresh_log = match self.setup.engine.open(&dir, self.setup.codecs.clone()) {
                Ok(log) => log,
                Err(err) => {
                    let _ = answer.send(Err(Unavailable::new(err.to_string())));
                    return Ok(());
                }
            };
            if let Err(err) = fresh_log.append(&preserved) {
                drop(fresh_log);
                let _ = answer.send(Err(Unavailable::new(err.to_string())));
                return Ok(());
            }
        }
        if let Err(why) = self.open() {
            let _ = answer.send(Err(Unavailable::new(why)));
            return Ok(());
        }
        let seed_result = match (self.actor.as_mut(), seed) {
            (Some(_), SessionSeed::Fresh) => Ok(Outputs::default()),
            (Some(actor), SessionSeed::Compacted { opening, notice }) => {
                actor.seed_compacted_context(&opening, notice, now)
            }
            (
                Some(actor),
                SessionSeed::Restored {
                    rows,
                    backend_session,
                    opening,
                },
            ) => actor.restore_session(rows, backend_session, opening, now),
            (None, _) => Err(ActorError::Io("agent did not reopen after rotation".into())),
        };
        if let Err(error) = seed_result {
            let _ = answer.send(Err(unavailable(&error)));
            return Err(error);
        }
        self.newest = None;
        self.listed_preview = None;
        self.visible_previews = (None, None);
        self.ended = None;
        self.finished = None;
        self.transcript_told = None;
        self.transcript_due = None;
        self.transcript_sent = None;
        self.update_previews();
        self.ended = self.last_end();
        self.finished = self.last_finished();
        let rotated = self.actor.as_ref().map(|actor| {
            let status = actor.status();
            RotatedSession {
                conversation_id: new_conversation_id,
                head_revision: status.head_revision,
                backend_session: status.backend_session,
            }
        });
        self.told = self.actor.as_ref().map(Actor::status);
        self.publish_view();
        match rotated {
            Some(rotated) => {
                let _ = answer.send(Ok(Ok(rotated)));
                Ok(())
            }
            None => {
                let _ = answer.send(Err(Unavailable::new(
                    "agent actor unavailable after rotation".to_string(),
                )));
                Ok(())
            }
        }
    }

    /// Something is asked of the agent's artifacts. What changed is published before the
    /// one who asked is answered, so that what it reads next is what it was told.
    pub(super) fn handle_artifact(
        &mut self,
        want: &Want,
        answer: Answer<Result<Done, Refused>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let pages = self.setup.blobs.as_ref();
        match library::carry_out(actor, &self.setup.record, want, now, pages) {
            Ok(carried) => {
                if let Some(item) = carried.taken_back {
                    self.queue_edit = Some(QueueEdit::Deleted(item));
                }
                for out in carried.outs {
                    self.after(out);
                }
                let _ = answer.send(Ok(carried.said));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// The goal tool, or an app for its user, asks something of the agent's goals. What the
    /// tool prints of a change is true once the change is written, and it is published
    /// before the one who asked is answered: the plan it reads next, from the routes or in
    /// the library, is the plan it was told.
    pub(super) fn handle_goal(
        &mut self,
        ask: &goaltool::Ask,
        caller: GoalCaller,
        answer: Answer<ToolAnswer>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        if let Some(active) = actor.active_delegation() {
            use goaltool::Ask as Goal;
            let guarded = matches!(
                ask,
                Goal::Create { .. }
                    | Goal::Step { .. }
                    | Goal::Act { .. }
                    | Goal::Finish { .. }
                    | Goal::Subgoal { .. }
            );
            let identity = match &caller {
                GoalCaller::Verified(id) => Some((id.as_str(), "owner", true)),
                GoalCaller::Peer(id, verified) => Some((id.as_str(), "peer", *verified)),
                GoalCaller::Default => Some((self.setup.record.agent_id.as_str(), "owner", false)),
                GoalCaller::System => None,
            };
            if guarded && let Some((id, kind, verified)) = identity {
                let ancestry = &self.setup.delegation_rejoin;
                if let Err(why) = clarp_kernel::goals::delegation::guard(
                    kind,
                    verified,
                    ancestry.descends_from(id, &active.delegate_agent_id),
                    ancestry.backend(id).as_deref(),
                ) {
                    let _ = answer.send(Ok(ToolAnswer::said(4, format!("agent_tasks: {why}"))));
                    return Ok(());
                }
            }
        }
        let owner = Owner {
            agent_id: &self.setup.record.agent_id,
            session: &self.setup.record.session,
        };
        if let goaltool::Ask::Subgoal {
            plan_id,
            action,
            data,
        } = ask
        {
            let verified = match &caller {
                GoalCaller::Verified(id) => Some(id.as_str()),
                _ => None,
            };
            let (said, written) =
                goaltool::subgoal(actor.goals(), plan_id, action, data, verified, now);
            let Some((change, event)) = written else {
                let _ = answer.send(Ok(said));
                return Ok(());
            };
            let out = actor.keep(
                &Kept {
                    goal: Some(&change),
                    subgoal_event: Some(&event),
                    ..Kept::default()
                },
                now,
            );
            match out {
                Ok(out) => {
                    self.after(out);
                    let _ = answer.send(Ok(said));
                    return Ok(());
                }
                Err(error) => {
                    let _ = answer.send(Err(unavailable(&error)));
                    return Err(error);
                }
            }
        }
        let (said, change) = with_goals(actor, now, |book, world| {
            goaltool::answer(book, owner, ask, world)
        });
        // A plan that is made is shown under the title it was given.
        let title = match ask {
            goaltool::Ask::Create { title, .. } => Some(title.trim()),
            _ => None,
        };
        use clarp_kernel::goals::ledger::Author;
        let author = match (&caller, ask) {
            (GoalCaller::Verified(id), _) => Author::Owner(Some(id)),
            (GoalCaller::Peer(id, verified), _) => Author::Peer(id, *verified),
            (GoalCaller::System, _) => Author::System,
            (_, goaltool::Ask::UserAct { .. }) => Author::User,
            (_, goaltool::Ask::Keeper { written, .. }) => Author::Keeper(&written.janitor_agent_id),
            _ => Author::Owner(None),
        };
        let written = match &change {
            Some(change) => keep_goal(actor, &self.setup.record, change, title, author, now),
            None => Ok(Outputs::default()),
        };
        match written {
            Ok(out) => {
                self.after(out);
                let _ = answer.send(Ok(said));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// Takes the library an agent brings from the Host it was on: every artifact as it
    /// was shown there, the pages of its reports kept first, all of it in one write.
    pub(super) fn handle_library(
        &mut self,
        artifacts: &[(Value, Vec<Value>)],
        answer: Answer<Result<usize, String>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let record = &self.setup.record;
        let maker = Maker {
            agent_id: &record.agent_id,
            session: &record.session,
            persona: &record.persona,
        };
        let mut arrived: Vec<Artifact> = Vec::new();
        for (shown, revisions) in artifacts {
            let here = |id: &str| {
                actor.artifacts().any(id).is_some()
                    || arrived.iter().any(|artifact| artifact.artifact_id == id)
            };
            let came = match actor.artifacts().taken_over(maker, shown, revisions, &here) {
                Ok(came) => came,
                Err(refused) => {
                    let _ = answer.send(Ok(Err(refused.message)));
                    return Ok(());
                }
            };
            for content in &came.pages {
                let name = reports::Page::of(content).blob();
                if let Err(error) = self.setup.blobs.put(&name, content.as_bytes()) {
                    let error = ActorError::Io(format!("a report's page was not kept: {error}"));
                    let _ = answer.send(Err(unavailable(&error)));
                    return Err(error);
                }
            }
            arrived.push(came.artifact);
        }
        let kept = Kept {
            artifacts: &arrived,
            ..Kept::default()
        };
        match actor.keep(&kept, now) {
            Ok(out) => {
                self.after(out);
                let _ = answer.send(Ok(Ok(arrived.len())));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// Takes the plans an agent brings from the Host it was on: each is written as it
    /// stood there, with the artifact it is shown as, and published before the answer.
    pub(super) fn handle_plans(
        &mut self,
        source: &str,
        plans: &[crate::edge::MovedPlan],
        answer: Answer<Result<usize, String>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let owner = Owner {
            agent_id: &self.setup.record.agent_id,
            session: &self.setup.record.session,
        };
        let mut outs = Vec::new();
        let mut taken = Ok(0);
        let imports: Vec<_> = plans
            .iter()
            .map(|p| {
                (
                    p.plan["plan_id"].as_str().unwrap_or("").to_owned(),
                    p.events.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        if let Err(why) = actor.validate_goal_import(&imports) {
            let _ = answer.send(Ok(Err(why.to_string())));
            return Ok(());
        }
        let import_high = imports
            .iter()
            .filter_map(|(_, rows)| rows.last().map(|e| e.event_id))
            .max()
            .unwrap_or(0);
        let entering_existing = actor.next_goal_event_id()? > 1;
        for moved in plans {
            let change = match actor
                .goals()
                .taken_over(owner, &moved.plan, &moved.documents)
            {
                Ok(change) => change,
                Err(why) => {
                    taken = Err(why.0);
                    break;
                }
            };
            let shown = if actor.artifacts().of_plan(&change.plan.plan_id).is_none() {
                plan_shown(
                    actor,
                    &self.setup.record,
                    &change,
                    Some(&change.plan.title),
                    now,
                )
            } else {
                None
            };
            let kept = Kept {
                goal: Some(&change),
                imported_events: moved.events.as_deref(),
                author: clarp_kernel::goals::ledger::Author::Legacy,
                entry_source: entering_existing.then_some(source),
                import_high,
                artifacts: shown.as_slice(),
                ..Kept::default()
            };
            let written = actor.keep(&kept, now);
            match written {
                Ok(out) => outs.push(out),
                Err(error) => {
                    let _ = answer.send(Err(unavailable(&error)));
                    return Err(error);
                }
            }
            taken = taken.map(|count| count + 1);
        }
        for out in outs {
            self.after(out);
        }
        let _ = answer.send(Ok(taken));
        Ok(())
    }
}
