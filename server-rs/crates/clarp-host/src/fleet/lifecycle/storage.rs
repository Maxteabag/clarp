//! Janitor/oracle-internal creation, agent adoption, record persistence, removal, and selection.

use super::super::*;
use super::*;

impl Fleet {
    /// Makes a janitor as one. An id or a session name another member has is not given
    /// twice, and neither is a tool this Host has not.
    pub(in crate::fleet) fn make_janitor(&mut self, seed: JanitorSeed) -> Result<AgentRecord, NotMade> {
        // One of the Host's own comes with its id, and is installed before anybody listens.
        // Any other is made because a request asked for it.
        let by_request = seed.agent_id.is_none();
        let agent_id = seed.agent_id.unwrap_or_else(|| ids::hex(8));
        let has_id = |member: &Arc<Member>| member.record.agent_id == agent_id;
        if seed.session.is_empty() || self.taken(&seed.session) || self.members.iter().any(has_id) {
            let why = "The janitor's identity is already owned";
            return Err(Told::new(409, "creation_conflict", why).into());
        }
        let default_cwd = &self.works.config.default_cwd;
        let cwd = crate::config::working_dir(&seed.cwd, &crate::config::home(), default_cwd);
        let record = AgentRecord {
            agent_id,
            session: seed.session,
            persona: seed.persona,
            backend: clarp_backend::canonical_id(&seed.backend).to_string(),
            cwd: cwd.display().to_string(),
            model: seed.model,
            effort: seed.effort,
            conversation_id: ids::uuid(),
            created_at_ms: self.now_ms(),
            is_janitor: true,
            role: JANITOR.to_string(),
            // No voice of its own, in the Python Host's two words for it: one for a janitor
            // the Host installs, one for a janitor a request makes.
            voice_id: if by_request { "" } else { "{}" }.to_string(),
            ..AgentRecord::default()
        };
        let setup = setup(&self.works, &self.delegation_desk, &self.versions, &record)?;
        if by_request {
            self.put_launch(&record)?;
        } else {
            self.put(&record)?;
        }
        self.members.push(Arc::new(Member {
            record: record.clone(),
            agent: agent::spawn(setup),
        }));
        self.publish();
        if by_request {
            // The apps are told that it is there as what it is so far, as the Python Host
            // tells them. That a chat is ready nobody is told: a janitor is not spoken to,
            // and the janitors' own word follows when it has its job.
            let (hub, now, new) = (&self.works.hub, self.now_ms(), agent::never_ran());
            hub.publish(wire::state(&record, &new, &record.backend, None), now);
            hub.publish(wire::activity(&record, &new), now);
        }
        Ok(record)
    }

    /// Lazily creates or synchronizes the anonymous internal Oracle primary agent.
    pub(in crate::fleet) fn ensure_oracle_internal(
        &mut self,
        backend: String,
        model: String,
        effort: String,
    ) -> Result<Result<Amended, NotMade>, Unavailable> {
        let backend = clarp_backend::canonical_id(backend.trim()).to_string();
        if clarp_backend::by_id(&backend).is_none() {
            return Ok(Err(
                format!("this Host has no backend named `{backend}`").into()
            ));
        }
        let model = model.trim().to_string();
        let effort = roster::effort(&effort, clarp_backend::efforts(&backend)).unwrap_or_default();
        if let Some(at) = self.members.iter().position(|member| {
            member.record.is_oracle_internal
                || member.record.session == clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION
        }) {
            let before = &self.members[at].record;
            let mut record = before.clone();
            record.backend = backend;
            record.model = model;
            record.effort = effort;
            record.is_oracle_internal = true;
            record.muted = true;
            record.heartbeat_enabled = false;
            record.is_janitor = false;
            record.archived_at_ms = None;
            record.archived_by = None;
            record.role = ORACLE_INTERNAL_ROLE.to_string();
            record.persona = "Oracle".to_string();
            if record.personality.is_empty() {
                record.personality = ORACLE_INTERNAL_PERSONALITY.to_string();
            }
            let (took, taken) = oneshot::channel();
            if record == *before {
                let _ = took.send(());
                return Ok(Ok(Amended { record, taken }));
            }
            self.replace(at, record.clone(), took)?;
            return Ok(Ok(Amended { record, taken }));
        }
        let record = AgentRecord {
            agent_id: ids::hex(8),
            session: clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION.to_string(),
            persona: "Oracle".to_string(),
            backend,
            cwd: self.works.config.default_cwd.display().to_string(),
            model,
            effort,
            conversation_id: ids::uuid(),
            created_at_ms: self.now_ms(),
            muted: true,
            heartbeat_enabled: false,
            is_janitor: false,
            is_oracle_internal: true,
            role: ORACLE_INTERNAL_ROLE.to_string(),
            voice_id: "{}".to_string(),
            personality: ORACLE_INTERNAL_PERSONALITY.to_string(),
            ..AgentRecord::default()
        };
        let setup = match setup(&self.works, &self.delegation_desk, &self.versions, &record) {
            Ok(setup) => setup,
            Err(why) => return Ok(Err(why.into())),
        };
        if let Err(why) = self.put(&record) {
            return Ok(Err(why.into()));
        }
        self.members.push(Arc::new(Member {
            record: record.clone(),
            agent: agent::spawn(setup),
        }));
        self.publish();
        let (took, taken) = oneshot::channel();
        let _ = took.send(());
        Ok(Ok(Amended { record, taken }))
    }

    pub(in crate::fleet) fn adopt(&mut self, mut record: AgentRecord) -> Result<Adopted, String> {
        if record.agent_id.trim().is_empty() || record.session.trim().is_empty() {
            return Err("an agent that arrives needs its id and its session name".to_string());
        }
        if self
            .members
            .iter()
            .any(|member| member.record.agent_id == record.agent_id)
        {
            return Err(format!(
                "this Host already has the agent {}",
                record.agent_id
            ));
        }
        if self.taken(&record.session) {
            return Err(format!(
                "this Host already has an agent called {}",
                record.session
            ));
        }
        if record.conversation_id.trim().is_empty() {
            record.conversation_id = ids::uuid();
        }
        record.deleted_at_ms = None;
        let setup = setup(&self.works, &self.delegation_desk, &self.versions, &record)?;
        let cwd = Path::new(&record.cwd);
        let cwd_created = match std::fs::metadata(cwd) {
            Ok(metadata) if metadata.is_dir() => false,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound && cwd.is_absolute() => {
                std::fs::create_dir_all(cwd).map_err(|why| {
                    format!("cannot create working directory {}: {why}", cwd.display())
                })?;
                true
            }
            _ => return Err(format!("{} is not a directory on this machine", record.cwd)),
        };
        self.put(&record)?;
        self.gone.remove(&record.agent_id);
        let member = Arc::new(Member {
            record: record.clone(),
            agent: if record.archived_at_ms.is_some() {
                agent::dormant(setup)
            } else {
                agent::spawn(setup)
            },
        });
        self.members.push(member.clone());
        self.publish();
        self.works
            .hub
            .publish(wire::roster_created(&record), self.now_ms());
        Ok(Adopted {
            member,
            cwd_created,
        })
    }

    pub(in crate::fleet) fn remember_owner(&mut self, record: &AgentRecord) {
        self.delegation_desk.known_record(record);
        if record.is_oracle_internal {
            return;
        }
        if !self
            .cwd_owners
            .get(&record.agent_id)
            .is_some_and(|(cwd, janitor)| cwd == &record.cwd && *janitor == record.is_janitor)
        {
            Arc::make_mut(&mut self.cwd_owners).insert(
                record.agent_id.clone(),
                (record.cwd.clone(), record.is_janitor),
            );
        }
    }

    /// The fleet is the single writer. A failed registration cannot count a launch.
    pub(in crate::fleet) fn put_launch(&mut self, record: &AgentRecord) -> Result<(), String> {
        let Some(usage) = launches::launched(&self.launch_usage, &record.cwd, self.now_ms()) else {
            return self.put(record);
        };
        let bytes = serde_json::to_vec(&usage).map_err(|e| e.to_string())?;
        let agent = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        self.store
            .put_together(&[
                (AGENTS.into(), record.agent_id.clone(), Some(agent)),
                (shelf(LAUNCH_USAGE), usage.path.clone(), Some(bytes)),
            ])
            .map_err(|e| e.to_string())?;
        Arc::make_mut(&mut self.launch_usage).insert(usage.path.clone(), usage);
        self.remember_owner(record);
        Ok(())
    }

    pub(in crate::fleet) fn put(&mut self, record: &AgentRecord) -> Result<(), String> {
        let stored = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        self.store
            .put(AGENTS, &record.agent_id, &stored)
            .map_err(|error| error.to_string())?;
        self.remember_owner(record);
        Ok(())
    }

    pub(in crate::fleet) fn stored_agent(&self, id: &str) -> Result<Option<AgentRecord>, Unavailable> {
        self.store
            .get(AGENTS, id)
            .map_err(|e| Unavailable::new(e.to_string()))?
            .map(|b| serde_json::from_slice(&b).map_err(|e| Unavailable::new(e.to_string())))
            .transpose()
    }
    pub(in crate::fleet) fn past_ledger(
        &self,
        plan: &str,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        let Some(record) = self
            .stored_agent(crate::goaltool::owner_of(plan))?
            .filter(|r| r.deleted_at_ms.is_some())
        else {
            return Ok((vec![], false));
        };
        if !record.ledger_retired {
            return Err(Unavailable::new(
                "goal ledger retirement is incomplete".into(),
            ));
        }
        let log = self
            .works
            .engine
            .open(
                &self
                    .works
                    .config
                    .data_dir
                    .join("agents")
                    .join(record.agent_id),
                self.works.codecs.clone(),
            )
            .map_err(|e| Unavailable::new(e.to_string()))?;
        clarp_actor::read_goal_events(log.as_ref(), plan, after, limit)
            .map_err(|e| Unavailable::new(e.to_string()))
    }

    pub(in crate::fleet) fn remove(&mut self, session: &str) -> Result<bool, Unavailable> {
        let of_the_roster =
            |member: &Arc<Member>| member.record.session == session && !member.record.is_janitor;
        let Some(at) = self.members.iter().position(of_the_roster) else {
            return Ok(false);
        };
        let mut record = self.members[at].record.clone();
        // An agent asked to close before is not stopped twice: it was deleted then.
        let asked_before = self.closing.get(&record.agent_id).copied();
        record.deleted_at_ms = Some(asked_before.unwrap_or_else(|| self.now_ms()));
        let agent = self.members[at].agent.clone();
        if asked_before.is_none() {
            self.stop_for_roster(&record, "agent deleted", Some(&agent))?;
            self.closing.insert(
                record.agent_id.clone(),
                record.deleted_at_ms.unwrap_or_default(),
            );
        }
        // Its thread is the one writer of what is its own: until it has closed, nothing of
        // that is touched, and the agent stays as it is. Its tombstone is kept.
        if !agent.close(agent::CLOSE_WITHIN) {
            return Err(Unavailable::new(format!(
                "The agent's thread did not answer within {} seconds, so it is not removed yet: ask again to finish removing it.",
                agent::CLOSE_WITHIN.as_secs()
            )));
        }
        self.closing.remove(&record.agent_id);
        self.gone.insert(
            record.agent_id.clone(),
            (record.persona.clone(), record.session.clone()),
        );
        self.members.remove(at);
        let retired = retire_goals(
            &self.works,
            &record,
            record.deleted_at_ms.unwrap_or_default(),
        );
        self.abandon_helpers_of(&record.agent_id)?;
        if self.focus.as_deref() == Some(record.agent_id.as_str()) {
            self.focus = None;
            // A focus that names no agent is left out when the Host starts again.
            if let Err(why) = self.store.delete(SETTINGS, FOCUS) {
                self.works.log.unkept("focus", &why.to_string());
            }
        }
        self.publish();
        self.tell_roster("deleted", session);
        // And that it stopped, because it was removed.
        let now = self.now_ms();
        for told in wire::removed(&record, now) {
            self.works.hub.publish(told, now);
        }
        if let Err(why) = retired.and_then(|()| {
            record.ledger_retired = true;
            self.put(&record)
        }) {
            // Removal was already published. The durable tombstone keeps past
            // pages closed until startup finishes the retirement.
            self.works.log.unkept("goal ledger retirement", &why);
        }
        Ok(true)
    }

    pub(in crate::fleet) fn select(
        &mut self,
        session: &str,
        announce: bool,
    ) -> Result<Option<AgentRecord>, Unavailable> {
        let Some(record) = self
            .members
            .iter()
            .find(|member| member.record.session == session && !member.record.is_janitor)
            .map(|member| member.record.clone())
        else {
            return Ok(None);
        };
        let already = self.focus.as_deref() == Some(record.agent_id.as_str());
        if !already {
            self.store
                .put(SETTINGS, FOCUS, record.agent_id.as_bytes())
                .map_err(|error| Unavailable::new(error.to_string()))?;
            self.focus = Some(record.agent_id.clone());
            self.publish();
        }
        if announce {
            let now = self.now_ms();
            let order = crate::pusher::observe_order(self.works.clock.as_ref());
            let mut focus = wire::focus(&record);
            crate::pusher::stamp_order_boundary(order, &mut focus);
            self.works.hub.publish(focus, now);
            // The chat is open on a device: the phones take its notifications down.
            self.works.pusher.read(crate::pusher::Read {
                order,
                session: record.session.clone(),
                decision_id: String::new(),
            });
        }
        Ok(Some(record))
    }
}
