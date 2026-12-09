//! Agent creation, relaunch, adoption, removal, focus selection, and janitor/Oracle provisioning.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use clarp_kernel::launch_directories as launches;
use clarp_kernel::personas::{self, Owner, PERSONALITY_MOST};
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use clarp_kernel::{helpers, python, roster};
use clarp_protocol::requests::CreateAgentRequest;
use clarp_speech::listen::strip;
use tokio::sync::oneshot;

use crate::agent::{self, Unavailable};
use crate::{ids, wire};

use super::boot::{retire_goals, setup};
use super::records::{bound_as, creation_picture, voice_or_contact};
use super::{
    AGENTS, Adopted, AgentRecord, Amended, ContactAsked, FOCUS, Fleet, JANITOR, JanitorSeed,
    LAUNCH_USAGE, Member, NotMade, ORACLE_INTERNAL_PERSONALITY, ORACLE_INTERNAL_ROLE, SETTINGS,
    Told, non_empty, picture_name, shelf,
};

impl Fleet {
    pub(super) fn tell_roster(&self, kind: &str, session: &str) {
        self.works
            .hub
            .publish(wire::roster(kind, session), self.now_ms());
    }

    pub(super) fn taken(&self, session: &str) -> bool {
        let reserved = session == clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION;
        let held = self.held.iter().any(|name| name.session == session);
        reserved
            || held
            || self
                .members
                .iter()
                .any(|member| member.record.session == session)
    }


    /// An agent started again in place, by the Python Host's rules for it
    /// (`policies/agent_spec.py`, with `replace_sid`): it has to have a name, be an agent
    /// of this Host and no janitor; what the request does not say stays as the agent has
    /// it; its name must be no other agent's. A tool this Host has not is refused, as for a
    /// new agent. With another tool the model it had is the old tool's and is not kept,
    /// and neither is an effort the new tool has not.
    pub(super) fn start_again(
        &mut self,
        replaces: &str,
        request: CreateAgentRequest,
        dry: bool,
    ) -> Result<AgentRecord, NotMade> {
        let persona = request.name.trim().to_string();
        if persona.is_empty() {
            return Err(Told::new(400, "name required", "name required").into());
        }
        let by_session = |member: &Arc<Member>| member.record.session == replaces;
        let Some(at) = self.members.iter().position(by_session) else {
            let why = "no such agent to replace";
            return Err(Told::new(404, why, why).into());
        };
        let before = self.members[at].record.clone();
        self.members[at]
            .agent
            .accepting_work()
            .map_err(|why| Told::new(503, agent::REMOVING_CODE, why.0))?;
        if before.is_janitor {
            let why = "Janitors are managed from their maintenance configuration";
            return Err(Told::new(409, "janitor_managed", why).into());
        }
        let said = |said: &Option<String>| said.as_deref().map_or("", strip).to_string();
        let cwd = match said(&request.cwd) {
            asked if asked.is_empty() => before.cwd.clone(),
            asked => {
                let default_cwd = &self.works.config.default_cwd;
                let cwd = crate::config::requested_working_dir(
                    &asked,
                    &crate::config::home(),
                    default_cwd,
                )
                .ok_or_else(|| Told::new(400, "cwd_not_found", "cwd is not a directory"))?;
                cwd.display().to_string()
            }
        };
        let backend = match said(&request.backend) {
            asked if asked.is_empty() => before.backend.clone(),
            asked => asked,
        };
        let backend = clarp_backend::canonical_id(&backend).to_string();
        if clarp_backend::by_id(&backend).is_none() {
            return Err(format!("this Host has no backend named `{backend}`").into());
        }
        if let Some(owner) = self.owner_of_name(&persona, &before.agent_id) {
            return Err(NotMade::Occupied {
                owner: owner.persona.clone(),
                session: owner.session.clone(),
            });
        }
        let another_tool = backend != clarp_backend::canonical_id(&before.backend);
        let model = match &request.model {
            Some(model) => model.trim().to_string(),
            None if another_tool => String::new(),
            None => before.model.clone(),
        };
        let efforts = clarp_backend::efforts(&backend);
        let effort = match &request.effort {
            Some(asked) => match roster::effort(asked, efforts) {
                Some(effort) => effort,
                None => {
                    let why = "invalid effort for backend";
                    return Err(Told::new(400, why, why).into());
                }
            },
            None if efforts.contains(&before.effort.as_str()) => before.effort.clone(),
            None => String::new(),
        };
        crate::mcp::check(&backend, request.mcp_servers.as_deref())?;
        let or_kept = |asked: String, kept: &str| {
            if asked.is_empty() {
                kept.to_string()
            } else {
                asked
            }
        };
        let parent = said(&request.parent);
        let role = said(&request.role);
        let change_lineage = !parent.is_empty() || !role.is_empty();
        let role = if role.is_empty() {
            before.role()
        } else {
            &role
        };
        let Some(role) = helpers::parse_role(role) else {
            return Err(Told::new(400, "invalid_role", "role must be 'agent' or 'helper'").into());
        };
        let parent_agent_id = if parent.is_empty() {
            before.parent_agent_id.clone()
        } else {
            let Some(parent_at) = self.place_of(&parent) else {
                let why = format!("No live agent matches parent '{parent}'.");
                return Err(Told::new(404, "parent_not_found", why).into());
            };
            Some(self.members[parent_at].record.agent_id.clone())
        };
        if change_lineage {
            self.check_relaunch_lineage(&before.agent_id, parent_agent_id.as_deref(), role)?;
        }
        let given = creation_picture(&said(&request.avatar_base64))?;
        let file = self.voice_pool_settings();
        let [named, cartesia, gemini] = crate::owner::personas(&file);
        let owner = Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let definition = self.book.named(&owner, &persona);
        let presented = |request: &Option<String>, key: &str, most: usize, before: &str| {
            let Some(request) = request else {
                return before.to_string();
            };
            let inherited = definition
                .as_ref()
                .and_then(|row| row[key].as_str())
                .unwrap_or("");
            let selected = if strip(request).is_empty() {
                strip(inherited)
            } else {
                strip(request)
            };
            python::first(selected, most).to_string()
        };
        let imported_avatar = if request.avatar_path.is_some() {
            definition
                .as_ref()
                .and_then(|row| row["id"].as_str())
                .and_then(|id| self.book.picture_of(&owner, id))
        } else {
            before.avatar.clone()
        };
        let voice_id = said(&request.voice_id);
        let voice_id = if clarp_kernel::said::has_voice(Some(&voice_id)) {
            voice_id
        } else {
            or_kept(before.voice_id.clone(), &voice_id)
        };
        let voice_id = voice_or_contact(voice_id, definition.as_ref());
        self.check_creation_voice(
            &file,
            &persona,
            &voice_id,
            definition.as_ref(),
            Some(&before),
        )?;
        Self::check_creation_effort(&backend, &model, &effort, &file)?;
        let (codex_home, codex_provider, agy_home, agy_provider, cloud_speech) =
            bound_as(&request, &backend, Some(&before))?;
        let record = AgentRecord {
            persona,
            backend,
            cwd,
            model,
            effort,
            codex_home,
            codex_provider,
            agy_home,
            agy_provider,
            cloud_speech,
            mcp_servers: request.mcp_servers.or(before.mcp_servers.clone()),
            voice_id,
            parent_agent_id,
            role: if role == "agent" {
                String::new()
            } else {
                role.to_string()
            },
            // A chat that was a helper's stays one when the agent is launched again as another.
            helper_chat: before.is_helper_chat(),
            helper_state: if change_lineage {
                helpers::initial_state(role).map(str::to_string)
            } else {
                before.helper_state.clone()
            },
            helper_completed_at_ms: if change_lineage {
                None
            } else {
                before.helper_completed_at_ms
            },
            avatar: given
                .as_ref()
                .map(|(_, digest)| digest.clone())
                .or(imported_avatar),
            personality: presented(
                &request.personality,
                "personality",
                PERSONALITY_MOST,
                &before.personality,
            ),
            avatar_symbol: presented(
                &request.avatar_symbol,
                "avatar_symbol",
                personas::SYMBOL_MOST,
                &before.avatar_symbol,
            ),
            // A conversation of a new name: an app that kept the old one drops it.
            conversation_id: ids::uuid(),
            ..before.clone()
        };
        if dry {
            return Ok(record);
        }
        if let Some((bytes, digest)) = &given {
            self.works
                .blobs
                .put(&picture_name(digest), bytes)
                .map_err(|error| error.to_string())?;
        }
        let (took, _taken) = oneshot::channel();
        self.put_launch(&record)?;
        self.replaced(at, record.clone(), took);
        self.works
            .hub
            .publish(wire::roster_started_again(&record), self.now_ms());
        Ok(record)
    }

    pub(super) fn check_creation_voice(
        &self,
        file: &toml::Table,
        persona: &str,
        voice_id: &str,
        definition: Option<&serde_json::Value>,
        before: Option<&AgentRecord>,
    ) -> Result<(), NotMade> {
        let Some(selected) = personas::cartesia_of(voice_id) else {
            return Ok(());
        };
        let settings = crate::owner::voices(file);
        let voice_of = |name: &str, voice: &str| {
            personas::cartesia_of(voice)
                .or_else(|| settings.cartesia_voice_for(name).map(str::to_owned))
        };
        let persona_voice = definition
            .and_then(|row| row["voice_id"].as_str())
            .unwrap_or("");
        if voice_of(persona, persona_voice).as_deref() == Some(selected.as_str())
            || before.is_some_and(|record| {
                voice_of(&record.persona, &record.voice_id).as_deref() == Some(selected.as_str())
            })
        {
            return Ok(());
        }
        if let Some(other) = self.members.iter().find(|member| {
            let record = &member.record;
            !record.is_janitor
                && before.is_none_or(|before| before.agent_id != record.agent_id)
                && voice_of(&record.persona, &record.voice_id).as_deref() == Some(selected.as_str())
        }) {
            let why = format!("That voice is already used by {}.", other.record.persona);
            return Err(Told::new(409, "voice_in_use", why).into());
        }
        Ok(())
    }

    pub(super) fn check_creation_effort(
        backend: &str,
        model: &str,
        effort: &str,
        file: &toml::Table,
    ) -> Result<(), NotMade> {
        // Antigravity over ACP sets its effort as the conversation's thinking level, apart from
        // its model: only the `agy` card folds it into a model's name.
        if backend == "agy"
            && !effort.is_empty()
            && (!model.is_empty()
                || crate::owner::text_at(file, &["agents", "agy_model"]).is_some())
        {
            let why = "AGY model-specific effort compatibility is unknown";
            return Err(Told::new(400, why, why).into());
        }
        Ok(())
    }

    pub(super) fn check_relaunch_lineage(
        &self,
        child: &str,
        parent: Option<&str>,
        role: &str,
    ) -> Result<(), NotMade> {
        let Some(parent) = parent else {
            return if role == "helper" {
                Err(Told::new(
                    400,
                    "helper_requires_parent",
                    "A helper needs a parent session.",
                )
                .into())
            } else {
                Ok(())
            };
        };
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        let mut next = Some(parent);
        while let Some(id) = next.filter(|id| seen.insert(*id)) {
            if id != parent {
                chain.push(id);
            }
            next = self
                .place_of_any(id)
                .and_then(|at| self.members[at].record.parent_agent_id.as_deref());
        }
        if let Some(code) = helpers::parent_refusal(child, parent, &chain) {
            let message = if code == "self_parent" {
                "An agent cannot be its own parent."
            } else {
                "That parent is already a descendant of this agent."
            };
            return Err(Told::new(409, code, message).into());
        }
        Ok(())
    }

    pub(super) fn create(
        &mut self,
        mut request: CreateAgentRequest,
        forked: Option<String>,
        contact: Option<ContactAsked>,
        catalogue: &VoiceCatalogue,
    ) -> Result<AgentRecord, NotMade> {
        if let Some(backend) = request.backend.as_mut() {
            let canonical = clarp_backend::canonical_id(backend.trim());
            if canonical != backend.as_str() {
                *backend = canonical.to_owned();
            }
        }
        if let Some(parent) = request
            .parent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(at) = self.place_of(parent) {
                self.members[at]
                    .agent
                    .accepting_work()
                    .map_err(|why| Told::new(503, agent::REMOVING_CODE, why.0))?;
            }
            match self.has_delegated_ancestor(parent) {
                Ok(true) => {
                    return Err(Told::new(
                        409,
                        "a bookkeeping delegate does not start helpers or forks",
                        "a bookkeeping delegate does not start helpers or forks",
                    )
                    .into());
                }
                Ok(false) => {}
                Err(why) => {
                    let code = "delegation_unavailable";
                    return Err(Told::new(why.status().as_u16(), code, why.message()).into());
                }
            }
        }
        // The contact asked for in place of a name of its own: its name, and no session of
        // its own (`agent_spec`: the session asked for is dropped).
        if let Some(contact) = contact {
            let backend = request
                .backend
                .as_deref()
                .map(str::trim)
                .filter(|backend| !backend.is_empty())
                .unwrap_or("claude")
                .to_string();
            match contact {
                ContactAsked::Pool { mint } => {
                    request.name = self.contact_of_launch(&backend, mint, catalogue)?;
                    request.session = None;
                }
                ContactAsked::Anonymous => {
                    request.name = self.anonymous_name(&backend);
                    request.session = None;
                    request.voice_id = Some("{}".into());
                    request.personality = None;
                    request.avatar_symbol = None;
                }
            }
        }
        let was_forked = forked.is_some();
        let persona = request.name.trim().to_string();
        if persona.is_empty() {
            return Err(Told::new(400, "name required", "name required").into());
        }
        // Where it works: what was asked for, or this Host's own directory for agents.
        let asked = request.cwd.as_deref().unwrap_or("");
        let default_cwd = &self.works.config.default_cwd;
        let cwd = crate::config::requested_working_dir(asked, &crate::config::home(), default_cwd)
            .ok_or_else(|| Told::new(400, "cwd_not_found", "cwd is not a directory"))?;
        let cwd = cwd.display().to_string();
        // One agent has a name at a time: who is written to by name must be one agent.
        if let Some(owner) = self.owner_of_name(&persona, "") {
            return Err(NotMade::Occupied {
                owner: owner.persona.clone(),
                session: owner.session.clone(),
            });
        }
        // The session name that was asked for is the agent's when no agent has it.
        let asked: String = request
            .session
            .as_deref()
            .unwrap_or("")
            .trim()
            .chars()
            .filter(|c| c.is_alphanumeric() || "._-".contains(*c))
            .collect();
        let session = if asked.is_empty() || self.taken(&asked) {
            let base = ids::slug(&persona);
            let mut session = base.clone();
            while self.taken(&session) {
                session = format!("{base}-{}", ids::hex(2));
            }
            session
        } else {
            asked
        };
        let backend = request
            .backend
            .as_deref()
            .and_then(non_empty)
            .unwrap_or_else(|| "claude".to_string());
        if clarp_backend::by_id(&backend).is_none() {
            return Err(format!("this Host has no backend named `{backend}`").into());
        }
        let said_effort = request.effort.as_deref().unwrap_or("");
        let Some(effort) = roster::effort(said_effort, clarp_backend::efforts(&backend)) else {
            let why = "invalid effort for backend";
            return Err(Told::new(400, why, why).into());
        };
        crate::mcp::check(&backend, request.mcp_servers.as_deref())?;
        // Who makes it, and as what.
        let Some(role) = helpers::parse_role(request.role.as_deref().unwrap_or("")) else {
            let why = "role must be 'agent' or 'helper'";
            return Err(Told::new(400, "invalid_role", why).into());
        };
        let said_parent = request.parent.as_deref().unwrap_or("").trim();
        let parent_idx = match (said_parent, self.place_of(said_parent)) {
            ("", _) => None,
            (_, Some(at)) => Some(at),
            (_, None) => {
                let why = format!("No live agent matches parent '{said_parent}'.");
                return Err(Told::new(404, "parent_not_found", why).into());
            }
        };
        let parent_turn_id = parent_idx.and_then(|at| {
            let view = self.members[at].agent.view();
            view.status.live.as_ref().map(|live| {
                live.trace_id
                    .clone()
                    .unwrap_or_else(|| live.turn.0.to_string())
            })
        });
        let parent = parent_idx.map(|at| &self.members[at].record);
        if role == "helper" && parent.is_none() {
            let why = "A helper needs a parent session.";
            return Err(Told::new(400, "helper_requires_parent", why).into());
        }
        // Who it is made as: the persona of its name, built in or the owner's own. What the
        // request does not say of the agent is the persona's, and is written down with the
        // agent, so that it keeps it under another name.
        let file = self.voice_pool_settings();
        let [named, cartesia, gemini] = crate::owner::personas(&file);
        let owner = Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let definition = self.book.named(&owner, &persona);
        let of_persona = |key: &str| {
            let persona = definition.as_ref();
            persona
                .and_then(|persona| persona[key].as_str())
                .unwrap_or("")
        };
        let asked = |said: &Option<String>| said.as_deref().map_or("", strip).to_string();
        let or_persona = |asked: String, key: &str, most: usize| {
            let chosen = if asked.is_empty() {
                strip(of_persona(key))
            } else {
                &asked
            };
            python::first(chosen, most).to_string()
        };
        let personality = or_persona(asked(&request.personality), "personality", PERSONALITY_MOST);
        let avatar_symbol = or_persona(
            asked(&request.avatar_symbol),
            "avatar_symbol",
            personas::SYMBOL_MOST,
        );
        let voice_id = voice_or_contact(asked(&request.voice_id), definition.as_ref());
        self.check_creation_voice(&file, &persona, &voice_id, definition.as_ref(), None)?;
        Self::check_creation_effort(
            &backend,
            request.model.as_deref().unwrap_or(""),
            &effort,
            &file,
        )?;
        // A helper of an agent bound to a provider of its own is given its words: it is bound
        // as its parent is (as a fork of it is), unless the request binds it itself.
        let inherits = request.codex_home.is_none()
            && request.codex_provider.is_none()
            && request.agy_home.is_none()
            && request.agy_provider.is_none();
        let (codex_home, codex_provider, agy_home, agy_provider, cloud_speech) =
            match parent.filter(|p| p.bound()) {
                Some(bound) if inherits => {
                    if bound.agy_bound() && !bound.codex_bound() {
                        if backend != clarp_backend::agy_acp::ID {
                            let why = format!(
                                "{} is bound to a model provider of its own, and its helpers run \
                                 on agy-acp on that provider: make it with backend agy-acp.",
                                bound.persona
                            );
                            return Err(Told::new(409, "own_provider", why).into());
                        }
                        let cloud_speech = request.cloud_speech.or(bound.cloud_speech);
                        (
                            String::new(),
                            String::new(),
                            bound.agy_home.clone(),
                            bound.agy_provider.clone(),
                            cloud_speech,
                        )
                    } else {
                        if backend != "codex" {
                            let why = format!(
                                "{} is bound to a model provider of its own, and its helpers run \
                                 on Codex on that provider: make it with backend codex.",
                                bound.persona
                            );
                            return Err(Told::new(409, "own_provider", why).into());
                        }
                        let cloud_speech = request.cloud_speech.or(bound.cloud_speech);
                        (
                            bound.codex_home.clone(),
                            bound.codex_provider.clone(),
                            String::new(),
                            String::new(),
                            cloud_speech,
                        )
                    }
                }
                _ => bound_as(&request, &backend, None)?,
            };
        let voice_id = self.assigned_voice(
            &file,
            &owner,
            &persona,
            &voice_id,
            catalogue,
            parent.filter(|_| role == "helper"),
        );
        // Its picture: the one it is given, else the one its persona has of its own.
        let given = creation_picture(&asked(&request.avatar_base64))?;
        let avatar = match &given {
            Some((_, digest)) => Some(digest.clone()),
            None => definition
                .as_ref()
                .and_then(|persona| persona["id"].as_str())
                .and_then(|id| self.book.picture_of(&owner, id)),
        };
        let record = AgentRecord {
            agent_id: ids::hex(8),
            session,
            persona,
            backend,
            cwd,
            model: request.model.unwrap_or_default().trim().to_string(),
            effort,
            mcp_servers: request.mcp_servers,
            codex_home,
            codex_provider,
            agy_home,
            agy_provider,
            cloud_speech,
            is_test: request.test.unwrap_or_default(),
            conversation_id: forked.unwrap_or_else(ids::uuid),
            created_at_ms: self.now_ms(),
            parent_agent_id: parent.map(|parent| parent.agent_id.clone()),
            parent_turn_id,
            role: if role == "helper" {
                role.to_string()
            } else {
                String::new()
            },
            helper_state: helpers::initial_state(role).map(str::to_string),
            voice_id,
            personality,
            avatar_symbol,
            avatar,
            ..AgentRecord::default()
        };
        // Refused before anything is written: an agent whose backend this Host lacks.
        let setup = setup(&self.works, &self.delegation_desk, &self.versions, &record)?;
        // Its picture is kept before the agent that names it.
        if let Some((bytes, digest)) = &given {
            let kept = self.works.blobs.put(&picture_name(digest), bytes);
            kept.map_err(|error| error.to_string())?;
        }
        self.put_launch(&record)?;
        self.members.push(Arc::new(Member {
            record: record.clone(),
            agent: agent::spawn(setup),
        }));
        self.publish();
        // The apps are told when the fleet has the agent: that it is there, and then what
        // an agent that has never run is doing, in the Python Host's order. That its
        // conversation changed is not said: nothing is in it, and the Python Host says so
        // when the first thing is written to it, as the agent's own thread does here.
        let (hub, now, new) = (&self.works.hub, self.now_ms(), agent::never_ran());
        let made = if was_forked {
            wire::roster_forked(&record)
        } else {
            wire::roster_created(&record)
        };
        hub.publish(made, now);
        hub.publish(wire::state(&record, &new, &record.backend, None), now);
        hub.publish(wire::activity(&record, &new), now);
        Ok(record)
    }

    /// Makes a janitor as one. An id or a session name another member has is not given
    /// twice, and neither is a tool this Host has not.
    pub(super) fn make_janitor(&mut self, seed: JanitorSeed) -> Result<AgentRecord, NotMade> {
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
    pub(super) fn ensure_oracle_internal(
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

    pub(super) fn adopt(&mut self, mut record: AgentRecord) -> Result<Adopted, String> {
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

    pub(super) fn remember_owner(&mut self, record: &AgentRecord) {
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
    pub(super) fn put_launch(&mut self, record: &AgentRecord) -> Result<(), String> {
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

    pub(super) fn put(&mut self, record: &AgentRecord) -> Result<(), String> {
        let stored = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        self.store
            .put(AGENTS, &record.agent_id, &stored)
            .map_err(|error| error.to_string())?;
        self.remember_owner(record);
        Ok(())
    }

    pub(super) fn stored_agent(&self, id: &str) -> Result<Option<AgentRecord>, Unavailable> {
        self.store
            .get(AGENTS, id)
            .map_err(|e| Unavailable::new(e.to_string()))?
            .map(|b| serde_json::from_slice(&b).map_err(|e| Unavailable::new(e.to_string())))
            .transpose()
    }
    pub(super) fn past_ledger(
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

    pub(super) fn remove(&mut self, session: &str) -> Result<bool, Unavailable> {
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

    pub(super) fn select(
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
            let order = crate::pusher::Order::observe(self.works.clock.as_ref());
            let mut focus = wire::focus(&record);
            order.boundary(&mut focus);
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
