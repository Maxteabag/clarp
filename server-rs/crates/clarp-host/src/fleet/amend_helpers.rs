//! Agent record mutations (`amend`) and helper lifecycle/supervision state transitions.

use std::sync::Arc;

use clarp_kernel::helpers;
use clarp_kernel::personas::Owner;
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use tokio::sync::oneshot;

use crate::agent::Unavailable;
use crate::wire;

use super::{
    AboveWork, AgentRecord, Amend, Amended, ArchivedBy, Directory, Fleet, JANITOR, Member,
    NotAmended, Told, doing,
};

impl Fleet {
    /// `of_any`: the change is the janitors' own, and may be of a janitor.
    pub(super) fn amend(
        &mut self,
        key: &str,
        change: Amend,
        of_any: bool,
    ) -> Result<Result<Amended, NotAmended>, Unavailable> {
        let found = if of_any {
            self.place_of_any(key)
        } else {
            self.place_of(key)
        };
        let Some(at) = found else {
            return Ok(Err(NotAmended::Unknown));
        };
        self.members[at].agent.accepting_work()?;
        // A contact chosen by the rule is chosen here, in the turn that gives it.
        let change = match change {
            Amend::ContactAuto(fetched) => match self.contact_of_assignment(at, &fetched)? {
                Some(name) => Amend::Contact(name, fetched),
                None => return Ok(Err(NotAmended::NoContact)),
            },
            other => other,
        };
        let before = &self.members[at].record;
        let mut record = before.clone();
        let assigned = matches!(change, Amend::Contact(..) | Amend::ContactAuto(_));
        // Who puts it away or takes it back, as the Host's log names them.
        let archiver = match &change {
            Amend::Archive(_) => Some(ArchivedBy::host().said()),
            Amend::ArchiveBy(_, by) => Some(by.said()),
            _ => None,
        };
        let edits_mcp = matches!(change, Amend::McpServers(_));
        match change {
            Amend::Mute(muted) => record.muted = muted,
            Amend::Snooze(until) => record.snoozed_until = until,
            Amend::Heartbeat(on) => record.heartbeat_enabled = on,
            Amend::Rename(name) => {
                if let Some(owner) = self.owner_of_name(&name, &record.agent_id) {
                    return Ok(Err(NotAmended::Occupied {
                        owner: owner.persona.clone(),
                        session: owner.session.clone(),
                    }));
                }
                if record.persona != name {
                    let file = self.voice_pool_settings();
                    let [roster, _, _] = crate::owner::personas(&file);
                    let host = clarp_kernel::voice_profile::HostView {
                        voices: crate::owner::voices(&file),
                        ..Default::default()
                    };
                    let pool = clarp_kernel::voice_pool::Pool {
                        host: &host,
                        configured_cartesia: &[],
                        catalogue: &VoiceCatalogue::default(),
                        roster: &roster,
                    };
                    record.voice_id = pool.pinned_before_rename(&record.persona, &record.voice_id);
                }
                record.persona = name;
            }
            // Put away again, an agent is put away now.
            Amend::Archive(archived) => {
                record.archived_at_ms = archived.then(|| self.now_ms());
                record.archived_by = archived.then(ArchivedBy::host);
            }
            Amend::ArchiveBy(archived, by) => {
                record.archived_at_ms = archived.then(|| self.now_ms());
                record.archived_by = archived.then_some(by);
            }
            Amend::Tune { model, effort } => {
                if let Some(model) = model {
                    record.model = model;
                }
                if let Some(effort) = effort {
                    record.effort = effort;
                }
            }
            Amend::Tool(backend) => record.backend = clarp_backend::canonical_id(&backend).into(),
            Amend::RetiredAgy => {
                if record.backend == clarp_backend::LEGACY_AGY {
                    record.backend = clarp_backend::agy_acp::ID.to_string();
                }
            }
            Amend::ToolChanged {
                backend,
                model,
                effort,
            } => {
                record.backend = backend;
                record.model = model;
                record.effort = effort;
            }
            Amend::McpServers(names) => record.mcp_servers = Some(names),
            Amend::Provider {
                codex_home,
                codex_provider,
                agy_home,
                agy_provider,
                cloud_speech,
            } => {
                record.codex_home = codex_home;
                record.codex_provider = codex_provider;
                record.agy_home = agy_home;
                record.agy_provider = agy_provider;
                record.cloud_speech = cloud_speech;
            }
            Amend::Readers(readers) => record.readers = readers,
            Amend::Voice {
                provider,
                voice,
                target_id,
                by_agent,
            } => {
                if record.agent_id != target_id {
                    return Ok(Err(NotAmended::Unknown));
                }
                // The binding or reader grant may have changed since the route's check.
                if let Some(by) = by_agent.as_ref() {
                    let caller = self
                        .members
                        .iter()
                        .find(|member| member.record.agent_id == *by);
                    if !caller.is_some_and(|caller| {
                        crate::bound_privacy::may_read(
                            &crate::bound_privacy::Reader::agent(&caller.record),
                            &record,
                        )
                    }) {
                        return Ok(Err(NotAmended::Unknown));
                    }
                }
                let occupied = self
                    .members
                    .iter()
                    .filter(|other| {
                        other.record.agent_id != record.agent_id
                            && !other.record.is_janitor
                            && !other.record.is_oracle_internal
                    })
                    .find(|other| {
                        clarp_kernel::said::resolve_voice(Some(&other.record.voice_id), &provider)
                            .as_deref()
                            == Some(voice.as_str())
                    });
                if let Some(other) = occupied {
                    return Ok(Err(NotAmended::Occupied {
                        owner: other.record.persona.clone(),
                        session: other.record.session.clone(),
                    }));
                }
                record.voice_id =
                    clarp_kernel::said::merge_voice(Some(&record.voice_id), &provider, &voice);
            }

            Amend::Narration(level) => record.narration = level,
            // A janitor is that and nothing else: no helper of anybody, and not woken by
            // the heartbeat. Let go, it is an agent like any other again.
            Amend::Janitor(is) => {
                record.is_janitor = is;
                record.change_role(if is {
                    JANITOR.to_string()
                } else {
                    String::new()
                });
                record.heartbeat_enabled = record.heartbeat_enabled && !is;
            }
            Amend::Portraits { kept, worn } => {
                record.portraits = kept;
                if worn.is_some() {
                    record.avatar = worn;
                }
            }
            // Chosen above.
            Amend::ContactAuto(_) => {}
            Amend::ConversationId(conversation_id) => {
                record.conversation_id = conversation_id;
            }
            Amend::Contact(name, catalogue) => {
                if let Some(owner) = self.owner_of_name(&name, &record.agent_id) {
                    return Ok(Err(NotAmended::Occupied {
                        owner: owner.persona.clone(),
                        session: owner.session.clone(),
                    }));
                }
                let file = self.voice_pool_settings();
                let [named, cartesia, gemini] = crate::owner::personas(&file);
                let owner = Owner {
                    roster: &named,
                    cartesia: &cartesia,
                    gemini: &gemini,
                };
                let Some(persona) = self.book.named(&owner, &name) else {
                    return Ok(Err(NotAmended::Unknown));
                };
                let of_persona = |key: &str| persona[key].as_str().unwrap_or("").to_string();
                record.persona = of_persona("name");
                let voice = of_persona("voice_id");
                let voice = if voice.is_empty() { "{}" } else { &voice };
                record.voice_id =
                    self.assigned_voice(&file, &owner, &record.persona, voice, &catalogue, None);
                record.personality = of_persona("personality");
                record.avatar_symbol = of_persona("avatar_symbol");
                record.avatar = persona["id"]
                    .as_str()
                    .and_then(|id| self.book.picture_of(&owner, id));
            }
        }
        let (took, taken) = oneshot::channel();
        if record == *before {
            let _ = took.send(());
            return Ok(Ok(Amended { record, taken }));
        }
        let renamed = record.persona != before.persona && !assigned;
        let roster_kind = if record.muted != before.muted {
            Some("mute-changed")
        } else if record.snoozed_until != before.snoozed_until {
            Some("snooze-changed")
        } else if record.archived_at_ms.is_some() != before.archived_at_ms.is_some()
            || record.archived_by != before.archived_by
        {
            // Put away again by someone else: the apps are told who it is now.
            Some("archive-changed")
        } else {
            None
        };
        // An MCP edit to an archived agent changes only its tool selection.
        let put_away = record.archived_at_ms.is_some() && !edits_mcp;
        self.replace(at, record.clone(), took)?;
        if renamed {
            self.works.hub.publish(
                wire::roster_renamed(&record.session, &record.persona),
                self.now_ms(),
            );
        }
        // Each archive and restore is a line in the Host's log: what, which agent, and who.
        if let Some(archiver) = &archiver {
            eprintln!(
                "clarp-host: agent {}: {} ({}) by {archiver} at {}",
                if record.archived_at_ms.is_some() {
                    "archived"
                } else {
                    "restored"
                },
                record.session,
                record.agent_id,
                wire::iso(self.now_ms()),
            );
        }
        if roster_kind == Some("archive-changed") {
            self.works
                .hub
                .publish(wire::roster_archived(&record), self.now_ms());
        } else if roster_kind == Some("snooze-changed") {
            self.works
                .hub
                .publish(wire::roster_snoozed(&record), self.now_ms());
        } else if let Some(kind) = roster_kind {
            self.tell_roster(kind, &record.session);
        }
        if put_away {
            self.abandon_helpers_of(&record.agent_id)?;
        }
        Ok(Ok(Amended { record, taken }))
    }

    /// Where the agent a request names is in the list: by its session name, or by its id.
    /// A janitor is no agent a request means: what is done to an agent of the roster is
    /// not done to one ([`Self::place_of_any`] is for who means either).
    pub(super) fn place_of(&self, key: &str) -> Option<usize> {
        self.place_of_any(key).filter(|at| {
            let record = &self.members[*at].record;
            !record.is_janitor && !record.is_oracle_internal
        })
    }

    /// Where a member of the fleet is in the list, an agent of the roster or a janitor.
    pub(super) fn place_of_any(&self, key: &str) -> Option<usize> {
        if key.is_empty() {
            return None;
        }
        let by = |find: &dyn Fn(&AgentRecord) -> bool| {
            self.members.iter().position(|member| find(&member.record))
        };
        by(&|record| record.session == key).or_else(|| by(&|record| record.agent_id == key))
    }

    /// Keeps an agent as a change left it, and tells its own thread and everyone who reads
    /// the fleet. `took` is done when the agent's thread has the change.
    pub(super) fn replace(
        &mut self,
        at: usize,
        record: AgentRecord,
        took: oneshot::Sender<()>,
    ) -> Result<(), Unavailable> {
        if record.archived_at_ms.is_some() && self.members[at].record.archived_at_ms.is_none() {
            self.stop_for_roster(&record, "agent archived", None)?;
        } else {
            self.put(&record).map_err(Unavailable::new)?;
        }
        self.replaced(at, record, took);
        Ok(())
    }

    pub(super) fn replaced(&mut self, at: usize, record: AgentRecord, took: oneshot::Sender<()>) {
        // The agent's thread is told in the order the fleet made the changes.
        let agent = self.members[at].agent.clone();
        agent.amended(record.clone(), took);
        self.members[at] = Arc::new(Member { record, agent });
        self.publish();
    }

    /// Moves a helper where an event takes it ([`helpers::next_state`]). Answers the state
    /// it then has, or nothing when the event changes nothing for it. `announce` tells
    /// the apps to read the list again.
    pub(super) fn helper_event(
        &mut self,
        agent_id: &str,
        event: &str,
        announce: bool,
    ) -> Result<Option<String>, Unavailable> {
        let Some(at) = self
            .members
            .iter()
            .position(|member| member.record.agent_id == agent_id)
        else {
            return Ok(None);
        };
        // A helper awaiting removal keeps its own tombstone, including when its parent goes.
        if self.members[at].agent.accepting_work().is_err() {
            return Ok(None);
        }
        let before = &self.members[at].record;
        let current = before.helper_state.as_deref().unwrap_or("");
        let Some(moved) = helpers::next_state(current, event) else {
            return Ok(None);
        };
        let view = self.members[at].agent.view();
        let last = view.status.last.as_ref();
        if event == "ended_unreported"
            && (!self.doing(&self.members[at]).idle()
                || last.is_none_or(|turn| {
                    turn.started_at_ms.is_none()
                        || turn.id.0 <= before.helper_accounted_turn.unwrap_or(0)
                }))
        {
            return Ok(None);
        }
        let mut record = before.clone();
        record.helper_state = Some(moved.state.to_string());
        record.helper_completed_at_ms = moved.completed.then(|| self.now_ms());
        let accounted = match event {
            "reported" => view
                .status
                .live
                .as_ref()
                .map(|live| live.turn.0)
                .or_else(|| last.map(|turn| turn.id.0)),
            "ended_unreported" | "marked_running" => last.map(|turn| turn.id.0),
            _ => None,
        };
        record.helper_accounted_turn = record.helper_accounted_turn.max(accounted);
        let before_dir = announce.then(|| self.directory.borrow().clone());
        let session = record.session.clone();
        // Nobody waits for the helper's own thread to have it.
        let (took, _taken) = oneshot::channel();
        self.replace(at, record, took)?;
        if let Some(before_dir) = before_dir {
            self.announce_helper_state(&before_dir, &session);
        }
        Ok(Some(moved.state.to_string()))
    }

    /// Explicit `/stop` on a helper: when it has no live turn, unpaused queue, active
    /// background job, or running child left, move `running` -> `ended-unreported` right away.
    pub(super) fn helper_stopped(&mut self, agent_id: &str) -> Result<Option<String>, Unavailable> {
        let Some(at) = self
            .members
            .iter()
            .position(|member| member.record.agent_id == agent_id)
        else {
            return Ok(None);
        };
        if self.members[at].agent.accepting_work().is_err() {
            return Ok(None);
        }
        let before = &self.members[at].record;
        if before.helper_state.as_deref() != Some("running") {
            return Ok(None);
        }
        if !self.doing(&self.members[at]).idle() {
            return Ok(None);
        }
        let view = self.members[at].agent.view();
        let last = view.status.last.as_ref();
        let mut record = before.clone();
        record.helper_state = Some("ended-unreported".to_string());
        record.helper_completed_at_ms = None;
        record.helper_accounted_turn = record.helper_accounted_turn.max(last.map(|turn| turn.id.0));
        let before_dir = self.directory.borrow().clone();
        let session = record.session.clone();
        let (took, _taken) = oneshot::channel();
        self.replace(at, record, took)?;
        self.announce_helper_state(&before_dir, &session);
        Ok(Some("ended-unreported".to_string()))
    }

    /// Announces `helper-state` for `changed_session` and any ancestor helper whose derived
    /// `AboveWork::helper_state` changed as a result.
    pub(super) fn announce_helper_state(&self, before_dir: &Directory, changed_session: &str) {
        self.tell_roster("helper-state", changed_session);
        let before_above = AboveWork::of(before_dir);
        let after_dir = self.directory.borrow().clone();
        let after_above = AboveWork::of(&after_dir);
        for member in &after_dir.members {
            if member.record.session == changed_session {
                continue;
            }
            let prev = before_dir
                .named(&member.record.agent_id)
                .and_then(|old| before_above.helper_state(old));
            let next = after_above.helper_state(member);
            if prev != next {
                self.tell_roster("helper-state", &member.record.session);
            }
        }
    }

    /// The helpers an agent made that are not finished lose it: it was removed or put
    /// away. Nothing else follows from that; a helper is never removed with its maker.
    pub(super) fn abandon_helpers_of(&mut self, agent_id: &str) -> Result<(), Unavailable> {
        let children: Vec<String> = self
            .members
            .iter()
            .filter(|member| member.record.parent_agent_id.as_deref() == Some(agent_id))
            .map(|member| member.record.agent_id.clone())
            .collect();
        for child in children {
            self.helper_event(&child, "parent_gone", false)?;
        }
        Ok(())
    }

    pub(super) fn noted(&mut self, sender: &str, target: &str) -> Result<(), Unavailable> {
        if sender.is_empty() || target.is_empty() || sender == target {
            return Ok(());
        }
        let parent_of = |agent_id: &str| {
            self.members
                .iter()
                .find(|member| member.record.agent_id == agent_id)
                .and_then(|member| member.record.parent_agent_id.clone())
        };
        let (senders, targets) = (parent_of(sender), parent_of(target));
        if senders.as_deref() == Some(target) {
            self.helper_event(sender, "reported", true)?;
            self.helper_reported(sender, target);
        } else if targets.as_deref() == Some(sender) {
            self.helper_event(target, "parent_prompted", true)?;
        }
        Ok(())
    }

    /// A helper reported to the agent that made it: the owner is told where they want it
    /// (event `helper_report`, off unless they chose it). The report itself is a message in
    /// the maker's chat, whose reply tells the owner as any reply does: this is only that it
    /// came. Nothing is published when the owner does not want it, so an app that does not
    /// know the event shows nothing of it.
    pub(super) fn helper_reported(&self, helper_id: &str, maker_id: &str) {
        use clarp_kernel::notify_events::{Event, KEY, Loc, Settings};
        let find = |id: &str| {
            self.members
                .iter()
                .find(|member| member.record.agent_id == id)
                .map(|member| &member.record)
        };
        let (Some(helper), Some(maker)) = (find(helper_id), find(maker_id)) else {
            return;
        };
        let settings = Settings::stored(self.settings.get(KEY).map(String::as_str));
        let muted = maker.muted || maker.is_helper() || maker.is_quiet();
        if !settings.alerts(Event::HelperReport, &maker.agent_id, muted, true) {
            return;
        }
        let now = self.now_ms();
        let body = Loc::new(
            "notify.body.helper_reported",
            &[crate::pusher::display_name(helper)],
        );
        let notification_id = format!("helper-{}-{now}", helper.agent_id);
        let order = crate::pusher::observe_order(self.works.clock.as_ref());
        let mut told = serde_json::json!({
            "type": "user-notification",
            "event": Event::HelperReport.id(),
            "notification_id": notification_id,
            "agent_id": maker.agent_id,
            "session": maker.session,
            "persona": maker.persona,
            "origin": "agent",
            "reason": "helper_report",
            "helper_agent_id": helper.agent_id,
            "helper_session": helper.session,
            "cause_message_id": "",
            "source_message_id": "",
            "preview": body.english(),
            "body_loc_key": body.key,
            "body_loc_args": body.args,
            "done_ts": now,
            "badge": false,
            "unread": false,
            "push": true,
            "alert": true,
            "muted": false,
        });
        crate::pusher::stamp_order_event(order, &mut told);
        self.works.hub.publish(told, now);
        let mut extra = serde_json::Map::new();
        extra.insert("helper_agent_id".into(), serde_json::json!(helper.agent_id));
        extra.insert("helper_session".into(), serde_json::json!(helper.session));
        self.works.pusher.turn_done(crate::pusher::TurnDone {
            order,
            session: maker.session.clone(),
            persona: maker.persona.clone(),
            notification_id,
            preview: body.english(),
            event: Event::HelperReport,
            agent_id: maker.agent_id.clone(),
            body_loc: Some(body),
            extra,
            ..crate::pusher::TurnDone::default()
        });
    }

    pub(super) fn mark(
        &mut self,
        key: &str,
        state: &str,
        by: &str,
    ) -> Result<Result<String, Told>, Unavailable> {
        let Some(event) = helpers::marked(state) else {
            let why = "state must be done, failed or running";
            return Ok(Err(Told::new(400, "invalid_state", why)));
        };
        let no_agent =
            |named: &str| Told::new(404, "agent_not_found", format!("No live agent: {named}"));
        let Some(at) = self.place_of(key) else {
            return Ok(Err(no_agent(key)));
        };
        self.members[at].agent.accepting_work()?;
        let helper = self.members[at].record.clone();
        if !helper.is_helper() {
            let why = format!("{} is not a helper", helper.session);
            return Ok(Err(Told::new(409, "not_a_helper", why)));
        }
        if !by.is_empty() {
            let Some(marker) = self.place_of(by) else {
                return Ok(Err(no_agent(by)));
            };
            if Some(&self.members[marker].record.agent_id) != helper.parent_agent_id.as_ref() {
                let why = "Only the helper's parent or the user may mark it";
                return Ok(Err(Told::new(403, "not_parent", why)));
            }
        }
        if helper.helper_state.as_deref() == Some(state) {
            return Ok(Ok(state.to_string()));
        }
        match self.helper_event(&helper.agent_id, event, true)? {
            Some(new) => Ok(Ok(new)),
            None => {
                let now = helper.helper_state.as_deref().unwrap_or("None");
                let why = format!("{} is {now}; cannot mark {state}", helper.session);
                Ok(Err(Told::new(409, "illegal_transition", why)))
            }
        }
    }

    /// What an agent is doing right now, as the list of agents counts it.
    pub(super) fn doing(&self, member: &Member) -> helpers::Doing {
        doing(&self.members, member)
    }

    pub(super) fn look_after_helpers(&mut self) -> Result<(), Unavailable> {
        let now = self.now_ms();
        let idle_after = self.works.config.helper_idle_after_ms;
        let quiet: Vec<_> = self
            .members
            .iter()
            .filter(|member| member.record.helper_state.as_deref() == Some("running"))
            .filter_map(|member| {
                let doing = self.doing(member);
                let view = member.agent.view();
                let ended = doing.idle()
                    && view.status.last.as_ref().is_some_and(|last| {
                        last.started_at_ms.is_some()
                            && last.id.0 > member.record.helper_accounted_turn.unwrap_or(0)
                    });
                let event = if ended {
                    "ended_unreported"
                } else if helpers::idle_due(Some("running"), &doing, now, idle_after) {
                    "went_idle"
                } else {
                    return None;
                };
                Some((member.record.agent_id.clone(), event))
            })
            .collect();
        for (agent_id, event) in quiet {
            self.helper_event(&agent_id, event, true)?;
        }
        let kept: Vec<helpers::Kept<'_>> = self
            .members
            .iter()
            .map(|member| helpers::Kept {
                agent_id: &member.record.agent_id,
                role: member.record.role(),
                helper_state: member.record.helper_state.as_deref().unwrap_or(""),
                archived: member.record.archived_at_ms.is_some(),
                helper_completed_at: member.record.helper_completed_at_ms,
            })
            .collect();
        let grace = self.works.config.helper_archive_grace_ms;
        let done: Vec<String> = helpers::archive_due(&kept, now, grace)
            .into_iter()
            .map(str::to_string)
            .collect();
        for agent_id in done {
            if let Ok(Ok(amended)) = self.amend(&agent_id, Amend::Archive(true), false) {
                self.tell_roster("helper-state", &amended.record.session);
            }
        }
        Ok(())
    }
}
