use super::super::*;

impl AgentHandle {
    /// Reads conversation pages from a committed read-only snapshot of an idle dormant agent
    /// without waking its OS thread, creating a `-wal` file, or replaying its journal and books.
    /// Returns `None` if the agent is awake, opening, missing metadata, needs a first-time helper
    /// chat mark, or wakes concurrently while reading (falling back cleanly to the live actor).
    pub(in crate::agent) async fn read_dormant_log<T: Send + 'static>(
        &self,
        which: Which,
        read: impl FnOnce(
            &dyn clarp_ports::log::AgentLog,
            &clarp_actor::DormantLogMeta,
            u64,
            Which,
        ) -> Result<T, ActorError>
        + Send
        + 'static,
    ) -> Option<T> {
        let (view, engine, dir, codecs, meta) = {
            let view = self.view.borrow().clone();
            if view.broken.is_some()
                || view.glanced
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
            {
                return None;
            }
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let ChannelState::Dormant(dormant) = &*slot else {
                return None;
            };
            let meta = dormant.dormant_log.as_ref()?;
            if which.is_helper_chat() && !meta.helper_chat_marked {
                return None;
            }
            (
                view,
                dormant.setup.engine.clone(),
                dormant.setup.profile.dir.clone(),
                dormant.setup.codecs.clone(),
                meta.clone(),
            )
        };
        let head_revision = view.status.head_revision;
        let effective_which = if matches!(which, Which::Chat { .. }) {
            which.of_helper(which.is_helper_chat() || meta.helper_chat_marked)
        } else {
            which
        };
        let result = crate::packed::run_heavy(move || {
            let log = engine.read_committed(&dir, codecs).ok()?;
            read(&*log, &meta, head_revision, effective_which).ok()
        })
        .await
        .flatten()?;
        if self.is_dormant() && Arc::ptr_eq(&self.view(), &view) {
            Some(result)
        } else {
            None
        }
    }

    pub async fn tail(&self, limit: usize, which: Which) -> Result<Page, Unavailable> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.tail_of(limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::Tail {
            limit,
            which,
            answer,
        })
        .await
    }

    /// Reads the tail of a chat only if it is already awake or has read-only dormant metadata.
    /// Never spawns an agent worker thread (used by fleet-wide scans like `GET /agent-conversations`).
    pub async fn tail_without_waking(&self, limit: usize, which: Which) -> Option<Page> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.tail_of(limit, actor.chat_read(which)))
            .await
        {
            return read.ok();
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Some(page);
        }
        if self.is_dormant() {
            return None;
        }
        self.ask(|answer| Ask::Tail {
            limit,
            which,
            answer,
        })
        .await
        .ok()
    }

    pub async fn after(
        &self,
        revision: u64,
        limit: usize,
        which: Which,
    ) -> Result<Page, Unavailable> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.after_of(revision, limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_after(log, meta, head, revision, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::After {
            revision,
            limit,
            which,
            answer,
        })
        .await
    }

    pub async fn before(
        &self,
        id: String,
        limit: usize,
        which: Which,
    ) -> Result<Option<Page>, Unavailable> {
        let asked = id.clone();
        if let Some(read) = self
            .read_glance(move |actor, _| actor.before_of(&asked, limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        let dormant_id = id.clone();
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_before(log, meta, head, &dormant_id, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::Before {
            id,
            limit,
            which,
            answer,
        })
        .await
    }

    /// Sets the agent's own label for what it is busy with beyond its turns.
    pub async fn label(&self, text: String) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Label { text, answer }).await
    }

    /// Takes back the agent's label that outlived its time, if it is still the one set at
    /// `set_at_ms`. Answers whether it was taken back.
    pub async fn retire_label(&self, set_at_ms: i64) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::RetireLabel { set_at_ms, answer })
            .await
    }

    /// Asks something of one of the agent's background jobs.
    pub async fn job(
        &self,
        command: JobCommand,
    ) -> Result<Result<JobChange, JobRefusal>, Unavailable> {
        self.job_with_origin(command, None).await
    }

    pub async fn job_with_origin(
        &self,
        command: JobCommand,
        origin: Option<clarp_kernel::provider_tasks::RegistrationOrigin>,
    ) -> Result<Result<JobChange, JobRefusal>, Unavailable> {
        self.ask(|answer| Ask::Job {
            command,
            origin,
            answer,
        })
        .await
    }

    pub async fn job_record(&self, id: String) -> Result<Option<Job>, Unavailable> {
        let dormant_hit = {
            let view = self.view.borrow().clone();
            if view.broken.is_none() && !view.glanced && self.is_dormant() {
                view.jobs.iter().find(|job| job.id == id).cloned()
            } else {
                None
            }
        };
        if let Some(job) = dormant_hit {
            return Ok(Some(job));
        }
        self.ask(|answer| Ask::JobRecord { id, answer }).await
    }
    pub async fn job_timeline(
        &self,
        id: String,
        limit: usize,
    ) -> Result<Vec<JobRecord>, Unavailable> {
        self.ask(|answer| Ask::JobTimeline { id, limit, answer })
            .await
    }

    /// One thing of the agent's conversation, by its id. `None`: there is no such thing.
    pub async fn goal_events(
        &self,
        plan: String,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::GoalEvents {
            plan,
            after,
            limit,
            answer,
        })
        .await
    }

    /// The keeper's first page and bounded starting cursor come from one actor ask.
    pub async fn keeper_events(
        &self,
        plan: String,
        after: i64,
    ) -> Result<(i64, Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::KeeperEvents {
            plan,
            after,
            answer,
        })
        .await
    }

    pub async fn row(&self, id: String) -> Result<Option<Versioned>, Unavailable> {
        let asked = id.clone();
        if let Some(read) = self.read_glance(move |actor, _| actor.row(&asked)).await {
            return read;
        }
        self.ask(|answer| Ask::Row { id, answer }).await
    }

    /// The delivery of the user sends of a page (send_delivery_state): the page's rows with
    /// theirs, and the fields of the answer, as the query asks.
    pub async fn delivery(
        &self,
        mut turns: Vec<Value>,
        query: clarp_kernel::delivery::Query,
        scope: clarp_kernel::delivery::Scope,
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Unavailable> {
        if self.view.borrow().broken.as_deref() == Some(OPENING) {
            let (glanced, asked, scoped) = (turns.clone(), query.clone(), scope.clone());
            if let Some(read) = self
                .read_glance(move |actor, _| {
                    let mut turns = glanced;
                    let top = actor.delivery(&mut turns, &asked, &scoped);
                    Ok((turns, top))
                })
                .await
            {
                return read;
            }
        }
        let dormant_delivery = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Dormant(dormant) => Some((
                        dormant.setup.record.agent_id.clone(),
                        view.status.stop_generation,
                    )),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some((agent_id, stop_generation)) = dormant_delivery {
            let top = clarp_actor::dormant_delivery(
                &agent_id,
                stop_generation,
                &mut turns,
                &query,
                &scope,
            );
            return Ok((turns, top));
        }
        self.ask(|answer| Ask::Delivery {
            turns,
            query,
            scope,
            answer,
        })
        .await
    }

    /// The revision the agent's conversation had at a time: what is newer than it
    /// ([`Self::after`]) is what was written after that time.
    pub async fn revision_at(&self, ts_ms: i64) -> Result<u64, Unavailable> {
        self.ask(|answer| Ask::RevisionAt { ts_ms, answer }).await
    }

}
