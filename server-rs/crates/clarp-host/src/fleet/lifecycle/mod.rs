//! Agent creation, relaunch, adoption, removal, focus selection, and janitor/Oracle provisioning.

mod storage;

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
    AgentRecord, ContactAsked, Fleet, Member, NotMade, Told, non_empty, picture_name,
};

impl Fleet {
    fn routing(&self) -> crate::config::EffectiveGateway {
        self.works.org.gateway(&self.works.config.gateway)
    }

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
        let routing = self.routing();
        let model = routing
            .selection(&backend, &model)
            .map_err(|code| Told::new(400, code, code))?
            .to_owned();
        let efforts = routing.efforts(&backend, &model);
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
        let routing = self.routing();
        if routing.profiles_only()
            && request
                .backend
                .as_deref()
                .is_none_or(|v| v.trim().is_empty())
        {
            request.backend = Some(clarp_backend::gateway::ID.into());
        }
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
        let model = routing
            .selection(&backend, request.model.as_deref().unwrap_or("").trim())
            .map_err(|code| Told::new(400, code, code))?
            .to_owned();
        let said_effort = request.effort.as_deref().unwrap_or("");
        let Some(effort) = roster::effort(said_effort, routing.efforts(&backend, &model)) else {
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
            model,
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

}
