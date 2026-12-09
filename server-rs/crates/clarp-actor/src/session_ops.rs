//! Transit holds, tool changes, compaction seeding, session restore, and labels.

use super::*;

impl Actor {
    /// Holds dispatch during a backend switch without changing the user's queue pause.
    pub fn hold_for_transit(&mut self, held: bool, now_ms: i64) -> Result<Outputs, ActorError> {
        self.recorder.hold_for_transit(held);
        if !held {
            return self.run_waiting(now_ms);
        }
        let mut out = Outputs::default();
        if let Some(Turn::Parked(waiting)) = self.recorder.agent().live()
            && waiting.wait.is_for_an_account()
            && !waiting.ran
            && self.recorder.agent().transit_resume().is_none()
        {
            let turn = waiting.id;
            out.absorb(self.hold_unsent(turn, Command::HoldUnsentForTransit { turn }, now_ms)?);
        }
        Ok(out)
    }

    pub fn run_waiting(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        if self.transit_resume_pending() || self.recorder.agent().checkpointed_for_transit() {
            return self.retry(now_ms);
        }
        if self.recorder.agent().live().is_some()
            || self.recorder.agent().waiting().next().is_none()
        {
            return Ok(Outputs::default());
        }
        self.asked(Command::RunWaiting, now_ms).map(|(_, out)| out)
    }

    pub fn transit_holds_queue(&self) -> bool {
        self.recorder.transit_held()
    }

    pub fn transit_resume_pending(&self) -> bool {
        self.recorder.agent().transit_resume().is_some()
    }

    /// What stands in the way of changing the agent's tool: whether a turn runs, and how many
    /// messages wait. `None`: nothing.
    pub fn busy_for_change(&self) -> Option<(bool, usize)> {
        let agent = self.recorder.agent();
        let live = agent.live().is_some()
            && !(self.recorder.transit_held() && agent.parked_for_transit().is_some());
        let waiting = agent.waiting().count();
        (live || waiting > 0 && !self.recorder.transit_held()).then_some((live, waiting))
    }

    /// The tools the agent's log last changed it from and to, since it was last started again.
    pub fn changed_tool(&self) -> Option<(String, String)> {
        self.recorder
            .agent()
            .changed()
            .map(|(from, to)| (from.to_string(), to.to_string()))
    }

    pub fn changed_tool_selection(&self) -> Option<&clarp_kernel::agent::ToolSelection> {
        self.recorder.agent().changed_selection()
    }

    /// What was said in the agent's conversation (since it was last started again), the
    /// oldest first: the user's words and the agent's answers, each with when, and with each
    /// answer the tools it used and what they gave back as the Host kept it. Thinking is not
    /// in it. Of a long conversation the newest part is read, until `most` signs are held and
    /// one more.
    pub fn said_so_far(
        &self,
        most: usize,
    ) -> Result<Vec<clarp_backend::transit::Said>, ActorError> {
        self.said_until(most, None)
    }

    /// [`Self::said_so_far`], without the message of the id `except` (the one a turn is for).
    pub(super) fn said_until(
        &self,
        most: usize,
        except: Option<&str>,
    ) -> Result<Vec<clarp_backend::transit::Said>, ActorError> {
        use clarp_backend::transit::{Role, Said as Carried, Used};
        const AT_A_TIME: usize = 200;
        let mut said: Vec<Carried> = Vec::new(); // the newest first
        let mut held = 0usize;
        let mut page = Some(self.tail_of(AT_A_TIME, Which::All)?);
        while let Some(rows) = page.take() {
            for row in rows.entries.iter().rev() {
                if row.live {
                    continue;
                }
                let used = |calls: &[ToolCall]| -> Vec<Used> {
                    calls
                        .iter()
                        .map(|call| Used::recorded(call, row.session.clone()))
                        .collect()
                };
                let one = match &row.entry {
                    // The user's compaction is the tool's own command, said to the tool that
                    // had the conversation: nothing that was said in it.
                    Entry::Message(message) if matches!(&message.origin, Origin::Trigger { name } if name == COMPACTION) =>
                    {
                        continue;
                    }
                    Entry::Message(message) if Some(message.id.as_str()) == except => continue,
                    // What an agent about to move was asked, and what it answered: carried at
                    // the head of its new session, where it does not fit whole.
                    Entry::Message(Message { origin, .. }) | Entry::Reply(Reply { origin, .. })
                        if matches!(origin, Origin::Trigger { name } if name == TRANSIT_SUMMARY) =>
                    {
                        continue;
                    }
                    Entry::Message(message) => {
                        Carried::new(Role::User, message.text.clone(), row.ts_ms)
                    }
                    Entry::Reply(reply) => {
                        let mut one = Carried::new(Role::Assistant, reply.text.clone(), row.ts_ms);
                        one.tools = used(&row.tools);
                        one
                    }
                    // A call that is a row by itself: an answer of no words.
                    Entry::Tool(call) if call.reply.is_none() => {
                        let mut one = Carried::new(Role::Assistant, "", row.ts_ms);
                        one.tools = used(std::slice::from_ref(call));
                        one
                    }
                    Entry::Imported(brought) => {
                        let text = brought.row["text"].as_str().unwrap_or_default().to_string();
                        match brought.row["role"].as_str() {
                            Some("user") => Carried::new(Role::User, text, row.ts_ms),
                            Some("assistant") => Carried::new(Role::Assistant, text, row.ts_ms),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                if one.text.trim().is_empty() && one.tools.is_empty() {
                    continue;
                }
                held += one.size();
                said.push(one);
            }
            let oldest = rows.entries.first().map(|row| row.entry.id().to_string());
            if held <= most
                && rows.has_more
                && let Some(oldest) = oldest
            {
                page = self.before_of(&oldest, AT_A_TIME, Which::All)?;
            }
        }
        said.reverse();
        // An answer of no words belongs to the answer before it, when one came just before:
        // its calls are that answer's.
        let mut joined: Vec<Carried> = Vec::with_capacity(said.len());
        for one in said {
            match joined.last_mut() {
                Some(last)
                    if one.role == Role::Assistant
                        && last.role == Role::Assistant
                        && one.text.trim().is_empty() =>
                {
                    last.tools.extend(one.tools);
                }
                _ => joined.push(one),
            }
        }
        Ok(joined)
    }

    /// The agent goes on with another tool, `backend`: the session of it its conversation was
    /// written as, or none, when its next turn is to begin one with the Host's record of it.
    /// `notice` is what its conversation says of the change, quietly, in the same write.
    /// The inner error is the agent's refusal: a turn runs, or messages wait.
    pub fn change_tool(
        &mut self,
        backend: &str,
        selection: clarp_kernel::agent::ToolSelection,
        backend_session: Option<String>,
        opening: Option<String>,
        notice: &str,
        now_ms: i64,
    ) -> Result<(Result<(), String>, Outputs), ActorError> {
        let from = self.backend_id().to_string();
        // A Claude session begins here: older launches in it cannot make jobs for this agent.
        let binding = backend_session
            .as_ref()
            .filter(|_| backend == "claude")
            .map(|native| clarp_kernel::provider_tasks::JournalEntry {
                native: native.clone(),
                session: clarp_kernel::provider_tasks::Session {
                    revision: 1,
                    bound_at: now_ms,
                    cwd: self.profile.cwd.to_string_lossy().into_owned(),
                    ..Default::default()
                },
                records: Vec::new(),
            });
        let mut batch = self.recorder.batch();
        let change = Command::ChangeTool {
            from,
            backend: backend.to_string(),
            selection: Some(selection),
            backend_session,
            opening,
        };
        if let Err(refusal) = batch.command(change, now_ms) {
            return Ok((Err(refusal.to_string()), Outputs::default()));
        }
        if !notice.trim().is_empty() {
            let said = Entry::Notice(Notice {
                id: format!("{TRANSIT_ROW}{now_ms}"),
                turn: None,
                code: Notice::TRANSIT.to_string(),
                text: notice.to_string(),
                trace_id: None,
                kind: None,
            });
            batch.item(written(&said, now_ms)?);
        }
        if let Some(entry) = &binding {
            batch.item(NewItem::new(
                kind::PROVIDER_JOBS,
                now_ms,
                serde_json::to_vec(entry).map_err(|e| ActorError::Corrupt(e.to_string()))?,
            ));
        }
        batch.commit()?;
        if let Some(entry) = binding {
            self.provider_sessions.insert(entry.native, entry.session);
        }
        // Which model answered, and how full the conversation was, were said of the tool the
        // agent left: its row says nothing of either until the new tool's first answer.
        self.remembered.answered_by = None;
        self.remembered.context_tokens = None;
        self.primed = None;
        let out = Outputs {
            changed: Changed {
                conversation: !notice.trim().is_empty(),
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((Ok(()), out))
    }

    /// Reads the contact's non-conversation durable records (goals, goal ledger, artifacts, and
    /// published media) in original log order so rotating `log.db` for a new or restored session
    /// keeps contact state intact.
    pub fn preserved_contact_items(&self) -> Result<Vec<NewItem>, ActorError> {
        const PAGE: usize = 512;
        let mut collected: Vec<(Seq, NewItem)> = Vec::new();
        for kinds in [
            kind::GOALS,
            Kinds::only(kind::GOAL_LEDGER),
            kind::ARTIFACTS,
            kind::PUBLISHED,
        ] {
            let mut after = 0;
            loop {
                let batch = self.recorder.log().read_after(after, kinds, PAGE)?;
                let Some(last) = batch.last() else {
                    break;
                };
                after = last.seq;
                for item in batch {
                    let mut preserved = NewItem::new(item.kind, item.ts_ms, item.body);
                    if let Some(key) = item.key {
                        preserved = preserved.keyed(key);
                    }
                    collected.push((item.seq, preserved));
                }
            }
        }
        collected.sort_by_key(|(seq, _)| *seq);
        Ok(collected.into_iter().map(|(_, item)| item).collect())
    }

    /// Seeds a freshly rotated session with compacted opening context (carried into the first turn
    /// on any backend, which starts a new native backend session) and an optional visible handoff
    /// notice row in the conversation.
    pub fn seed_compacted_context(
        &mut self,
        opening: &str,
        notice: Option<ImportedRow>,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let backend = self.backend_id().to_string();
        let has_notice = notice.is_some();
        let mut batch = self.recorder.batch();
        if !opening.trim().is_empty() {
            let seed = Command::ChangeTool {
                from: backend.clone(),
                backend,
                selection: None,
                backend_session: None,
                opening: Some(opening.to_string()),
            };
            batch.command(seed, now_ms).map_err(JournalError::Refused)?;
        }
        if let Some(row) = notice {
            let ts_ms = row.ts_ms;
            let piece = Entry::Imported(Imported {
                id: row.id,
                row: row.row,
            });
            batch.item(written(&piece, ts_ms)?);
        }
        batch.commit()?;
        self.remembered.answered_by = None;
        self.remembered.context_tokens = None;
        self.primed = None;
        self.unstored_changes = 0;
        Ok(Outputs {
            changed: Changed {
                conversation: has_notice,
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Restores an archived session's rows into a freshly rotated log, binding `backend_session`
    /// when it is valid for the current backend or seeding `opening` carried context otherwise.
    pub fn restore_session(
        &mut self,
        rows: Vec<ImportedRow>,
        backend_session: Option<String>,
        opening: Option<String>,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let has_rows = !rows.is_empty();
        let valid_session = backend_session.filter(|id| clarp_kernel::native_session_name(id));
        let binding = if self.backend_id() == "claude" {
            valid_session
                .as_ref()
                .map(|native| clarp_kernel::provider_tasks::JournalEntry {
                    native: native.clone(),
                    session: clarp_kernel::provider_tasks::Session {
                        revision: 1,
                        bound_at: now_ms,
                        cwd: self.profile.cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                    records: Vec::new(),
                })
        } else {
            None
        };
        let backend = self.backend_id().to_string();
        let mut batch = self.recorder.batch();
        for row in rows {
            let ts_ms = row.ts_ms;
            let piece = Entry::Imported(Imported {
                id: row.id,
                row: row.row,
            });
            batch.item(written(&piece, ts_ms)?);
        }
        if let Some(session_id) = valid_session {
            batch
                .command(
                    Command::TakeUp {
                        backend_session: session_id,
                    },
                    now_ms,
                )
                .map_err(JournalError::Refused)?;
        } else if let Some(opening_text) = opening.filter(|text| !text.trim().is_empty()) {
            batch
                .command(
                    Command::ChangeTool {
                        from: backend.clone(),
                        backend,
                        selection: None,
                        backend_session: None,
                        opening: Some(opening_text),
                    },
                    now_ms,
                )
                .map_err(JournalError::Refused)?;
        }
        if let Some(entry) = &binding {
            batch.item(NewItem::new(
                kind::PROVIDER_JOBS,
                now_ms,
                serde_json::to_vec(entry).map_err(|e| ActorError::Corrupt(e.to_string()))?,
            ));
        }
        batch.commit()?;
        if let Some(entry) = binding {
            self.provider_sessions.insert(entry.native, entry.session);
        }
        self.remembered.answered_by = None;
        self.remembered.context_tokens = None;
        self.primed = None;
        self.unstored_changes = 0;
        Ok(Outputs {
            changed: Changed {
                conversation: has_rows,
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// The agent says what it is busy with beyond its turns, or with an empty label, that it
    /// no longer is.
    pub fn label(&mut self, text: &str, now_ms: i64) -> Result<Outputs, ActorError> {
        let command = Command::Label {
            text: text.to_string(),
        };
        self.recorder.handle(command, now_ms)?;
        Ok(Outputs {
            changed: Changed {
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Takes back a label that outlived its time, if it is still the one set at `set_at_ms`.
    /// Returns whether it was taken back.
    pub fn retire_label(
        &mut self,
        set_at_ms: i64,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        let before = self.status().label_at_ms;
        self.recorder
            .handle(Command::RetireLabel { set_at_ms }, now_ms)?;
        let retired = before.is_some() && self.status().label_at_ms.is_none();
        let out = Outputs {
            changed: Changed {
                status: retired,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((retired, out))
    }
}
