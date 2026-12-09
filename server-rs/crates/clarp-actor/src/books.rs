//! Conversation paging and per-agent books (jobs, goals, artifacts, media, speech).

use super::*;

impl Actor {
    /// The newest `limit` things of the conversation, as a chat opens.
    pub fn tail(&self, limit: usize) -> Result<Page, ActorError> {
        self.tail_of(limit, Which::All)
    }

    /// How a chat is read: as a helper's (`which` says so, from the agent's role now), or as one
    /// that was ever read as a helper's. The first read as a helper's marks the chat so, once
    /// and for good: the turns other agents gave it stay its conversation when its role changes,
    /// so a row that entered that view never leaves it.
    ///
    /// The read never fails for the mark: one that cannot be read or written now is read as
    /// absent, and written at a later read.
    pub fn chat_of(&mut self, which: Which, now_ms: i64) -> Which {
        if !matches!(which, Which::Chat { .. }) {
            return which;
        }
        let marked = self.helper_chat_marked();
        if which.is_helper_chat() && !marked {
            let mut batch = self.recorder.batch();
            batch.item(
                NewItem::new(kind::HELPER_CHAT, now_ms, Vec::new()).keyed(kind::HELPER_CHAT_KEY),
            );
            // A mark not written now is written at a later read: this one goes on without it.
            let _ = batch.commit();
        }
        which.of_helper(which.is_helper_chat() || marked)
    }

    /// How a chat is read, as [`Actor::chat_of`] reads it, without marking it: what a glance
    /// answers (issue 935). The mark is written by the actor's own first read.
    pub fn chat_read(&self, which: Which) -> Which {
        if !matches!(which, Which::Chat { .. }) {
            return which;
        }
        which.of_helper(which.is_helper_chat() || self.helper_chat_marked())
    }

    /// Whether the chat was once read as a helper's.
    pub(super) fn helper_chat_marked(&self) -> bool {
        self.recorder
            .log()
            .find(kind::HELPER_CHAT_KEY)
            .ok()
            .flatten()
            .is_some_and(|item| item.kind == kind::HELPER_CHAT)
    }

    /// The newest `limit` things a reader asks for.
    pub fn tail_of(&self, limit: usize, which: Which) -> Result<Page, ActorError> {
        let page = conversation::tail(
            self.recorder.log(),
            self.drafts(),
            self.span(),
            limit,
            which,
        )?;
        self.with_sessions(page)
    }

    /// The newest `limit` things the agent's log has of any of its conversations, also of
    /// those that ended when it was started again. What a list of chats shows of an agent
    /// is the last thing that was said: an agent that was started again shows it until
    /// something is said in its new conversation.
    pub fn tail_of_any(&self, limit: usize, which: Which) -> Result<Page, ActorError> {
        let whole = conversation::Span {
            floor: 0,
            head_revision: self.head_revision(),
            imported_anchors: Some(&self.imported_anchors),
            anchor_cache: Some(&self.anchor_cache),
        };
        conversation::tail(self.recorder.log(), self.drafts(), whole, limit, which)
    }

    pub fn visible_previews(
        &self,
        candidate: impl Fn(&Entry) -> bool,
        limit: usize,
    ) -> Result<(Option<Versioned>, Option<Versioned>), ActorError> {
        conversation::visible_previews(self.recorder.log(), self.drafts(), candidate, limit)
    }

    /// Up to `limit` things that are newer than `revision`, as a client catches up.
    pub fn after(&self, revision: u64, limit: usize) -> Result<Page, ActorError> {
        self.after_of(revision, limit, Which::All)
    }

    /// The revision the conversation had at a time: what is newer than it is what was
    /// written after that time ([`conversation::revision_at`]).
    pub fn revision_at(&self, ts_ms: i64) -> Result<u64, ActorError> {
        conversation::revision_at(self.recorder.log(), self.span(), ts_ms)
    }

    /// What was said in the conversation before the message of this id, the oldest first,
    /// each with whether the user said it: as much of its end as a record that is carried
    /// into a new conversation can hold ([`told::restored`]), and no more is read.
    pub(super) fn said_before(&self, own: &str) -> Result<Vec<(bool, String)>, ActorError> {
        const AT_A_TIME: usize = 200;
        let mut said: Vec<(bool, String)> = Vec::new(); // the newest first
        let mut held = 0;
        let mut page = Some(self.tail_of(AT_A_TIME, Which::All)?);
        while let Some(rows) = page.take() {
            for row in rows.entries.iter().rev() {
                let (by_user, text) = match &row.entry {
                    Entry::Message(message) if message.id != own => (true, message.text.clone()),
                    Entry::Reply(reply) => (false, reply.text.clone()),
                    Entry::Imported(brought) => {
                        let text = brought.row["text"].as_str().unwrap_or_default().to_string();
                        match brought.row["role"].as_str() {
                            Some("user") => (true, text),
                            Some("assistant") => (false, text),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                held += text.chars().count().min(told::RESTORED_OF_ONE);
                said.push((by_user, text));
            }
            let oldest = rows.entries.first().map(|row| row.entry.id().to_string());
            if held < told::RESTORED_MOST
                && rows.has_more
                && let Some(oldest) = oldest
            {
                page = self.before_of(&oldest, AT_A_TIME, Which::All)?;
            }
        }
        said.reverse();
        Ok(said)
    }

    /// Up to `limit` things a reader asks for that are newer than `revision`.
    pub fn after_of(&self, revision: u64, limit: usize, which: Which) -> Result<Page, ActorError> {
        let page = conversation::after(
            self.recorder.log(),
            revision,
            self.drafts(),
            self.span(),
            limit,
            which,
        )?;
        self.with_sessions(page)
    }

    /// The agent's background jobs.
    pub fn jobs(&self) -> &JobBook {
        &self.jobs
    }

    /// Carries out what a worker, a person or the Host asks of a background job. `revision`
    /// is the number the change gets if it is one. The inner error is a command that makes
    /// no sense; a command that changes nothing is not an error.
    pub fn job(
        &mut self,
        command: JobCommand,
        now_ms: i64,
        mut revision: impl FnMut() -> u64,
    ) -> Result<(Result<JobChange, JobRefusal>, Outputs), ActorError> {
        let registered = matches!(command, JobCommand::Register { .. });
        let mut change = match self.jobs.decide(command, now_ms, revision()) {
            Ok(change) => change,
            Err(refusal) => return Ok((Err(refusal), Outputs::default())),
        };
        let mut out = Outputs::default();
        if let Some(record) = &mut change.record {
            let mut invalidated = Vec::new();
            if registered {
                let previous = self.jobs.get(&record.job.id).map(|j| &j.metadata);
                for metadata in std::iter::once(&record.job.metadata).chain(previous) {
                    let (Some("claude"), Some(native), Some(tool)) = (
                        metadata["provider"].as_str(),
                        metadata["native_session_id"].as_str(),
                        metadata["tool_use_id"].as_str(),
                    ) else {
                        continue;
                    };
                    let id =
                        clarp_kernel::provider_tasks::job_id(&self.profile.agent_id, native, tool);
                    if let Some(job) = self.jobs.get(&id).filter(|j| j.provider_owned()) {
                        let mut job = job.clone();
                        job.revision = record.job.revision;
                        record.job.revision = revision();
                        invalidated.push(JobRecord {
                            job,
                            at_ms: now_ms,
                            note: "Display projection changed; native task lifecycle unchanged"
                                .into(),
                            timeline: true,
                        });
                    }
                }
                change.job = Some(record.job.clone());
            }
            let mut batch = self.recorder.batch();
            for entry in invalidated.iter().chain(std::iter::once(&*record)) {
                batch.item(record_item(
                    kind::JOB,
                    format!("j-{}", entry.job.id),
                    entry,
                    now_ms,
                )?);
            }
            batch.commit()?;
            for entry in invalidated.iter().chain(std::iter::once(&*record)) {
                self.jobs.apply(entry);
                self.remember_job_event(entry);
            }
            out.changed.jobs = true;
        }
        if let Some(beat) = &change.beat {
            // Not written, but shown: how long ago a job was heard from is read off it.
            self.jobs.beat(beat);
            out.changed.jobs = true;
        }
        Ok((Ok(change), out))
    }

    pub(super) fn remember_job_event(&mut self, record: &JobRecord) {
        if record.timeline || !record.job.provider_owned() {
            self.job_events.push(JobEvent {
                id: record.job.id.clone(),
                revision: record.job.revision,
                at: record.at_ms,
            });
        }
    }
    pub fn take_job_events(&mut self) -> Vec<JobEvent> {
        std::mem::take(&mut self.job_events)
    }

    /// The agent's goals and plans.
    pub fn goals(&self) -> &GoalBook {
        &self.goals
    }

    /// What the agent made for its user and what it asks its user.
    pub fn artifacts(&self) -> &ArtifactBook {
        &self.artifacts
    }

    /// The files the agent published.
    pub fn media(&self) -> &MediaBook {
        &self.media
    }

    /// The lines the agent says aloud.
    pub fn speech(&self) -> &SpeechBook {
        &self.speech
    }

    /// Writes lines as they stand now, and takes them into the book.
    pub(super) fn write_lines(&mut self, lines: &[Spoken], now_ms: i64) -> Result<(), ActorError> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut batch = self.recorder.batch();
        for line in lines {
            batch.item(record_item(kind::LINE, line.id.clone(), line, now_ms)?);
        }
        batch.commit()?;
        for line in lines {
            self.speech.apply(line);
        }
        Ok(())
    }

    /// An engine takes the line that is spoken next. `None`: nothing of this agent's is to
    /// be spoken now, because nothing waits or because a line of its is being spoken.
    pub fn claim_line(&mut self, now_ms: i64) -> Result<Option<Spoken>, ActorError> {
        self.speech.forget_before(now_ms - KEPT_FOR_MS);
        let taken = self
            .speech
            .next()
            .and_then(|line| line.claimed(now_ms).ok());
        if let Some(line) = &taken {
            self.write_lines(std::slice::from_ref(line), now_ms)?;
        }
        Ok(taken)
    }

    /// A spoken line answers the owner if its durable reply says so. This also
    /// reads lines kept before the current Host version, without reprojecting a chat.
    pub fn line_answers_owner(&self, line: &Spoken) -> bool {
        let Some(item) = self.recorder.log().find(&line.reply).ok().flatten() else {
            return false;
        };
        matches!(Entry::from_item(&item), Ok(Some(Entry::Reply(reply)))
            if reply.turn == line.turn && reply.origin.is_user_send())
    }

    /// The line an engine took has a clip: its number on this Host and its file, the
    /// engine and the voice that are asked first, and the number of the event the clip was
    /// announced with. `None`: the agent has no such line being spoken without a clip.
    pub fn line_begun(
        &mut self,
        id: &str,
        clip: (u64, &str),
        asked: (&str, &str),
        event_id: Option<u64>,
        now_ms: i64,
    ) -> Result<Option<Spoken>, ActorError> {
        let line = self.speech.get(id);
        let begun = line.and_then(|line| line.begun(clip, asked, event_id).ok());
        if let Some(line) = &begun {
            self.write_lines(std::slice::from_ref(line), now_ms)?;
        }
        Ok(begun)
    }

    /// The one who took a line is done with it: the clip it made of it is whole, or the
    /// line was not spoken, or not all of it, and why. `clip` is the clip it made, or none.
    /// `None`: the agent has no such line being spoken with that clip.
    pub fn line_ended(
        &mut self,
        id: &str,
        clip: Option<u64>,
        outcome: Result<Said<'_>, &str>,
        now_ms: i64,
    ) -> Result<Option<Spoken>, ActorError> {
        let line = self.speech.get(id);
        let ended = line.and_then(|line| line.ended(clip, outcome, now_ms).ok());
        if let Some(line) = &ended {
            self.write_lines(std::slice::from_ref(line), now_ms)?;
        }
        Ok(ended)
    }

    /// A clip that was held back is announced to the apps with the event of this number.
    /// Answers whether the agent has that clip.
    pub fn line_announced(
        &mut self,
        clip_id: u64,
        (event_id, across): (u64, bool),
        now_ms: i64,
    ) -> Result<bool, ActorError> {
        let Some(line) = self.speech.by_clip(clip_id) else {
            return Ok(false);
        };
        let announced = line.announced(event_id, across);
        self.write_lines(std::slice::from_ref(&announced), now_ms)?;
        Ok(true)
    }

    /// Copies playback receipts after the lines already waiting or being spoken.
    /// The caller projects only playback state over the actor's current lines.
    pub fn mirror_playback(
        &mut self,
        project: impl FnMut(&Spoken) -> Option<Spoken>,
        now_ms: i64,
    ) -> Result<bool, ActorError> {
        let lines = self.speech.lines();
        if lines
            .iter()
            .any(|line| matches!(line.state, LineState::Queued | LineState::Speaking))
        {
            return Ok(false);
        }
        let copied: Vec<_> = lines.iter().filter_map(project).collect();
        self.write_lines(&copied, now_ms)?;
        Ok(true)
    }

    /// The lines that still wait are taken back: nothing more of what was said is spoken.
    /// Answers how many there were.
    pub fn drop_lines(&mut self, now_ms: i64) -> Result<usize, ActorError> {
        let waiting = self.speech.waiting();
        let dropped: Vec<Spoken> = waiting
            .filter_map(|line| line.dropped(now_ms).ok())
            .collect();
        self.write_lines(&dropped, now_ms)?;
        Ok(dropped.len())
    }

    pub(super) fn open_goal_ledger(&mut self, now: i64) -> Result<(), ActorError> {
        if self.recorder.log().find("ledger/installed")?.is_some() {
            return Ok(());
        }
        let plans: Vec<_> = self
            .goals
            .plans()
            .filter(|p| p.goal.is_some())
            .map(|p| p.plan_id.clone())
            .collect();
        for id in plans {
            // A tail and corrected summary are committed together. A crash
            // between plans resumes without relabelling any existing events.
            if goal_ledger::has_plan(self.recorder.log(), &id)? {
                continue;
            }
            let plan = self
                .goals
                .plan(&id)
                .ok_or_else(|| ActorError::Corrupt("missing legacy plan".into()))?;
            let events = ledger::legacy(plan);
            let mut change = GoalChange {
                plan: plan.clone(),
                documents: Vec::new(),
            };
            change.plan.event_count = events.len() as i64;
            change.plan.last_event_at = events.iter().map(|e| e.at).max();
            let mut items = Vec::new();
            let baseline =
                goal_ledger::stage(self.recorder.log(), &id, events, 0, 0, now, &mut items)?;
            let mut record = self.goals.record(&change, now);
            record.import_keeper_cursor(plan, None, baseline);
            items.push(record_item(kind::GOAL, format!("g-{id}"), &record, now)?);
            let mut batch = self.recorder.batch();
            for item in items {
                batch.item(item);
            }
            batch.commit()?;
            self.goals.apply(&record);
        }
        // Avoid adding any log item merely for opening a brand-new agent.
        if self.goals.plans().any(|p| p.goal.is_some()) {
            let mut batch = self.recorder.batch();
            batch.item(record_item(
                kind::GOAL_LEDGER,
                "ledger/installed".into(),
                &true,
                now,
            )?);
            batch.commit()?;
        }
        Ok(())
    }

    pub fn goal_events(
        &self,
        plan: &str,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<LedgerEvent>, bool), ActorError> {
        goal_ledger::page(self.recorder.log(), plan, after, limit)
    }

    pub fn next_goal_event_id(&self) -> Result<i64, ActorError> {
        goal_ledger::next_id(self.recorder.log())
    }

    pub fn validate_goal_import(
        &self,
        plans: &[(String, &[LedgerEvent])],
    ) -> Result<(), ActorError> {
        goal_ledger::check_import(self.recorder.log(), plans)
    }

    /// Writes what was decided on the agent's books, all of it in one append, and takes it.
    pub fn keep(&mut self, kept: &Kept<'_>, now_ms: i64) -> Result<Outputs, ActorError> {
        let mut written = self.written(kept, now_ms)?;
        let mut out = Outputs::default();
        let mut batch = self.recorder.batch();
        for item in std::mem::take(&mut written.items) {
            batch.item(item);
        }
        batch.commit()?;
        self.take_written(&written, &mut out);
        Ok(out)
    }

    /// What the log is to keep of changes to the books.
    pub(super) fn written(&self, kept: &Kept<'_>, now_ms: i64) -> Result<Written, ActorError> {
        let mut goal = kept.goal.map(|change| self.goals.record(change, now_ms));
        let artifacts: Vec<ArtifactRecord> = kept
            .artifacts
            .iter()
            .map(|artifact| ArtifactBook::record(artifact, now_ms))
            .collect();
        let mut items = Vec::new();
        if let Some(change) = kept.goal {
            let plan = &change.plan;
            let (mut events, imported) = match kept.imported_events {
                Some(imports) => (imports.to_vec(), imports.len()),
                None if kept.subgoal_event.is_some() => {
                    (kept.subgoal_event.into_iter().cloned().collect(), 0)
                }
                None if matches!(kept.author, Author::Legacy) => (ledger::legacy(plan), 0),
                None => (
                    ledger::changes(self.goals.plan(&plan.plan_id), plan, kept.author)
                        .into_iter()
                        .map(|(_, e)| e)
                        .collect(),
                    0,
                ),
            };
            if let Some(source) = kept.entry_source {
                events.push(ledger::entry_marker(plan, source, &events, now_ms));
            }
            if let Some(record) = goal
                .as_mut()
                .filter(|_| kept.imported_events.is_some() || matches!(kept.author, Author::Legacy))
            {
                record.accounting = Some(
                    events
                        .iter()
                        .filter_map(clarp_kernel::goals::bookkeeping::accounting_row)
                        .collect(),
                );
                record.event_count = i64::try_from(events.len())
                    .map_err(|_| ActorError::Corrupt("too many imported goal events".into()))?;
                record.last_event_at = events.iter().map(|e| e.at).max();
                if events.is_empty() && plan.goal.is_some() {
                    // An explicitly empty incoming ledger must stay empty after a restart.
                    goal_ledger::mark_empty(&plan.plan_id, now_ms, &mut items)?;
                }
            }
            let last = goal_ledger::stage(
                self.recorder.log(),
                &plan.plan_id,
                events,
                imported,
                kept.import_high,
                now_ms,
                &mut items,
            )?;
            if let Some(record) = goal
                .as_mut()
                .filter(|_| matches!(kept.author, Author::Legacy) || kept.imported_events.is_some())
            {
                // For an entry into an existing owner the entry marker is new, even
                // when all the source history has already been seen by its keeper.
                let baseline = last - i64::from(kept.entry_source.is_some());
                record.import_keeper_cursor(plan, kept.imported_events, baseline);
            }
        }
        if let Some(record) = &goal {
            let key = format!("g-{}", record.plan_id);
            items.push(record_item(kind::GOAL, key, record, now_ms)?);
        }
        if let Some((delegation, requested)) = kept.applied_cursor {
            items.push(goal_ledger::cursor(
                self.recorder.log(),
                delegation,
                requested,
                now_ms,
                &items,
            )?);
        }
        for record in &artifacts {
            let key = format!("a-{}", record.artifact.artifact_id);
            items.push(record_item(kind::ARTIFACT, key, record, now_ms)?);
        }
        for asset in kept.media {
            let key = format!("m-{}", asset.asset_id);
            items.push(record_item(kind::MEDIA, key, asset, now_ms)?);
        }
        Ok(Written {
            items,
            goal,
            artifacts,
            media: kept.media.to_vec(),
        })
    }

    /// Takes into the books what is in the log now.
    pub(super) fn take_written(&mut self, written: &Written, out: &mut Outputs) {
        if let Some(record) = &written.goal {
            self.goals.apply(record);
            out.changed.goals = true;
        }
        for record in &written.artifacts {
            self.artifacts.apply(record);
            out.changed.artifacts = true;
        }
        for asset in &written.media {
            self.media.apply(asset);
            out.changed.media = true;
        }
    }

    /// Counts every running job as heard from now: after the machine slept, what was not
    /// heard meanwhile says nothing about the workers.
    pub fn jobs_heard_at(&mut self, now_ms: i64) {
        self.jobs.heard_at(now_ms);
    }

    /// A job's timeline: the newest `limit` of its changes, oldest first.
    pub fn job_timeline(&self, id: &str, limit: usize) -> Result<Vec<JobRecord>, ActorError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Use the key index for direct `JOB` records and the single-kind index for
        // `PROVIDER_JOBS`, avoiding a full-table scan across `kind BETWEEN 300 AND 399`.
        let key = format!("j-{id}");
        let mut merged: Vec<(Seq, usize, JobRecord)> = Vec::new();
        for item in self
            .recorder
            .log()
            .with_key_prefix(&key, Kinds::only(kind::JOB))?
        {
            if item.kind != kind::JOB || item.key.as_deref() != Some(key.as_str()) {
                continue;
            }
            let record: JobRecord = serde_json::from_slice(&item.body).map_err(|error| {
                ActorError::Corrupt(format!(
                    "log item {} is not the job record its kind says: {error}",
                    item.seq
                ))
            })?;
            if record.timeline {
                merged.push((item.seq, 0, record));
            }
        }
        if merged.len() > limit {
            let excess = merged.len() - limit;
            merged.drain(..excess);
        }
        let mut provider_found = 0usize;
        let mut before = Seq::MAX;
        while provider_found < limit {
            let page = self.recorder.log().read_before(
                before,
                Kinds::only(kind::PROVIDER_JOBS),
                BOOK_REPLAY_WINDOW,
            )?;
            let Some(first) = page.first() else { break };
            let done = page.len() < BOOK_REPLAY_WINDOW;
            before = first.seq;
            for item in page.iter().rev() {
                let entry: clarp_kernel::provider_tasks::JournalEntry =
                    serde_json::from_slice(&item.body)
                        .map_err(|e| ActorError::Corrupt(e.to_string()))?;
                for (idx, record) in entry.records.into_iter().enumerate().rev() {
                    if record.timeline && record.job.id == id {
                        merged.push((item.seq, idx, record));
                        provider_found += 1;
                        if provider_found >= limit {
                            break;
                        }
                    }
                }
                if provider_found >= limit {
                    break;
                }
            }
            if done {
                break;
            }
        }
        merged.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
        merged.truncate(limit);
        merged.reverse();
        Ok(merged.into_iter().map(|(_, _, record)| record).collect())
    }

    /// The stored row with this id, as it is now.
    pub fn row(&self, id: &str) -> Result<Option<Versioned>, ActorError> {
        conversation::one(self.recorder.log(), id)
    }

    /// The `limit` things before the one with this id, as a chat scrolls back. `None` when the
    /// conversation has no such thing.
    pub fn before(&self, id: &str, limit: usize) -> Result<Option<Page>, ActorError> {
        self.before_of(id, limit, Which::All)
    }

    /// The `limit` things a reader asks for before the one with this id.
    pub fn before_of(
        &self,
        id: &str,
        limit: usize,
        which: Which,
    ) -> Result<Option<Page>, ActorError> {
        let Some(item) = self.recorder.log().find(id)? else {
            return Ok(None);
        };
        let page = conversation::older(
            self.recorder.log(),
            item.seq,
            &[],
            self.span(),
            limit,
            which,
        )?;
        self.with_sessions(page).map(Some)
    }
}
