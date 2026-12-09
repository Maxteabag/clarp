//! Contact personas, voice pool assignment, minted contacts, and avatar synchronization.

use std::sync::Arc;

use clarp_kernel::personas::{self, Kept, Owner, Wanted};
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use clarp_kernel::{languages, roster};
use tokio::sync::oneshot;

use crate::agent::Unavailable;
use crate::{ids, wire};

use super::{
    AgentRecord, Fleet, LOOKS, NotMade, PERSONAS, PersonaRemoval, PersonaSaid, Told, picture_name,
};

impl Fleet {
    pub(super) fn voice_pool_settings(&self) -> toml::Table {
        let mut file = crate::owner::OwnerFile::new(self.works.config.speech_keys.clone())
            .read()
            .unwrap_or_default();
        crate::owner::apply_speech_settings(&mut file, |key| {
            self.settings.get(key).map(String::as_str)
        });
        file
    }

    /// The assignment and the write run in the same fleet turn.
    pub(super) fn assigned_voice(
        &self,
        file: &toml::Table,
        owner: &Owner<'_>,
        name: &str,
        stored: &str,
        catalogue: &VoiceCatalogue,
        parent: Option<&AgentRecord>,
    ) -> String {
        let host = clarp_kernel::voice_profile::HostView {
            voices: crate::owner::voices(file),
            agent_languages: languages::languages(
                self.settings
                    .get(languages::AGENT_LANGUAGES_KEY)
                    .map(String::as_str),
            ),
            language: languages::selected(
                self.settings
                    .get(languages::LANGUAGE_KEY)
                    .map(String::as_str),
                &self.works.config.speech_language,
            ),
            ..Default::default()
        };
        let configured = crate::owner::cartesia_pool(file);
        let pool = clarp_kernel::voice_pool::Pool {
            host: &host,
            configured_cartesia: &configured,
            catalogue,
            roster: owner.roster,
        };
        fn voice_of(record: &AgentRecord) -> clarp_kernel::voice_pool::User<'_> {
            clarp_kernel::voice_pool::User {
                name: &record.persona,
                stored: &record.voice_id,
                builtin: false,
                archived: record.archived_at_ms.is_some(),
                agent_id: Some(&record.agent_id),
                created_at_ms: record.created_at_ms,
            }
        }
        let inherited = parent.map(|parent| pool.inherited(name, stored, &voice_of(parent)));
        let contacts = self.book.listed(owner);
        let resting: Vec<_> = self
            .held
            .iter()
            .filter_map(|held| self.stored_agent(&held.agent_id).ok().flatten())
            .filter(|record| record.deleted_at_ms.is_none())
            .collect();
        let agents = self
            .members
            .iter()
            .map(|member| &member.record)
            .chain(&resting)
            .filter(|record| !record.is_janitor)
            .map(voice_of);
        let contacts = contacts
            .iter()
            .map(|contact| clarp_kernel::voice_pool::User {
                name: contact["name"].as_str().unwrap_or(""),
                stored: contact["voice_id"].as_str().unwrap_or(""),
                builtin: contact["builtin"] == true,
                archived: false,
                agent_id: None,
                created_at_ms: self.book.created_at(contact["id"].as_str().unwrap_or("")),
            });
        let users: Vec<_> = agents.chain(contacts).collect();
        let assigned = pool.assign(name, inherited.as_deref().unwrap_or(stored), &users, || {
            self.members
                .iter()
                .filter(|member| !member.record.is_janitor)
                .filter_map(|member| {
                    let view = member.agent.view();
                    let newest = view
                        .speech
                        .lines()
                        .iter()
                        .filter_map(|line| line.clip_id)
                        .max()
                        .and_then(|id| i64::try_from(id).ok())?;
                    Some((member.record.agent_id.clone(), newest))
                })
                .collect()
        });
        if let Some(note) = assigned.catalogue_miss {
            eprintln!(
                "voicePoolNoCatalogueVoice provider=cartesia language={} eligible=0 total={}",
                note.language, note.total
            );
        }
        for note in assigned.exhausted {
            eprintln!(
                "voicePoolExhausted provider={} pool={} reused={} archived_only={} last_used_ms={} shared_by={}",
                note.provider,
                note.size,
                note.reused,
                if note.archived_only { "True" } else { "False" },
                note.last_used_ms,
                note.shared_by
            );
        }
        assigned.stored
    }

    /// The owner makes a persona, or changes one. What is kept is written before anybody
    /// is told: the picture first, then what names it.
    pub(super) fn persona_write(
        &mut self,
        original: Option<&str>,
        said: &PersonaSaid,
        fetched: &VoiceCatalogue,
        announce: bool,
    ) -> Result<Result<serde_json::Value, String>, Unavailable> {
        let file = self.voice_pool_settings();
        let [roster, cartesia, gemini] = crate::owner::personas(&file);
        let owner = Owner {
            roster: &roster,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let name = personas::named(&said.name).unwrap_or_else(|| said.name.clone());
        let fill = |voice: &str| self.assigned_voice(&file, &owner, &name, voice, fetched, None);
        let voice_id = if let Some(original) = original {
            self.book
                .named(&owner, original)
                .filter(|row| row["builtin"] != true)
                .map_or_else(String::new, |current| {
                    clarp_kernel::voice_pool::contact_voice_edit(
                        current["voice_id"].as_str().unwrap_or(""),
                        &said.voice_id,
                        said.base_voice_id.as_deref(),
                        fill,
                    )
                })
        } else {
            fill(&said.voice_id)
        };
        let wanted = Wanted {
            name: &said.name,
            voice_id: &voice_id,
            avatar_symbol: &said.avatar_symbol,
            personality: &said.personality,
            picture: &said.picture,
        };
        let mut book = (*self.book).clone();
        let changed = match original {
            None => {
                let id = format!("persona-{}", ids::hex(8));
                book.create(&owner, &wanted, (&id, ""), self.now_ms())
            }
            Some(original) => book.update(&owner, original, &wanted, ""),
        };
        let change = match changed {
            Ok(change) => change,
            Err(why) => return Ok(Err(why)),
        };
        let failed = |error: clarp_ports::kv::StoreError| Unavailable::new(error.to_string());
        let (table, id, kept, digest) = match &change.kept {
            Kept::Made(made) => (
                PERSONAS,
                &made.persona_id,
                serde_json::to_vec(made),
                &made.avatar,
            ),
            Kept::Look(look) => (
                LOOKS,
                &look.persona_id,
                serde_json::to_vec(look),
                &look.avatar,
            ),
        };
        if let (Some(bytes), Some(digest)) = (&change.picture, digest) {
            let name = picture_name(digest);
            self.works.blobs.put(&name, bytes).map_err(failed)?;
        }
        let kept = kept.map_err(|error| Unavailable::new(error.to_string()))?;
        self.store.put(table, id, &kept).map_err(failed)?;
        let told = book.told(&owner, &change.kept);
        self.book = Arc::new(book);
        self.publish();
        let kind = if original.is_none() {
            "persona-created"
        } else {
            "persona-updated"
        };
        if announce {
            self.works
                .hub
                .publish(wire::roster_personas(kind), self.now_ms());
        }
        Ok(Ok(told))
    }

    /// A picture made for a contact, kept in this turn: on the contact where it is still the
    /// owner's own and has neither picture nor symbol (looked at again now: one may have come
    /// meanwhile, `generate_for_persona`), and on every agent that goes by its name with
    /// neither of its own (`agents.sync_contact_avatar`). The apps are told the contact
    /// changed, with its name.
    pub(super) fn picture_made(
        &mut self,
        persona_id: &str,
        picture: &[u8],
    ) -> Result<Option<String>, Unavailable> {
        let listed = self.personas_listed();
        let Some(persona) = listed
            .iter()
            .find(|persona| persona["id"] == persona_id && persona["builtin"] == false)
        else {
            return Ok(None);
        };
        let text = |key: &str| persona[key].as_str().unwrap_or("").to_string();
        if !text("avatar_url").is_empty() || !text("avatar_symbol").is_empty() {
            return Ok(None);
        }
        let name = text("name");
        // The picture alone changes (`personas.update_avatar`): kept under its digest, and the
        // contact's record with that digest and nothing else of it written again.
        let Ok(Some((bytes, made_digest))) =
            personas::picture(&clarp_kernel::python::b64encode(picture))
        else {
            return Ok(None);
        };
        let [named, cartesia, gemini] = self.works.telling.owner_tables();
        let owner = Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let mut book = (*self.book).clone();
        let Some(made) = book.set_picture(&owner, persona_id, &made_digest) else {
            return Ok(None);
        };
        let failed = |error: clarp_ports::kv::StoreError| Unavailable::new(error.to_string());
        self.works
            .blobs
            .put(&picture_name(&made_digest), &bytes)
            .map_err(failed)?;
        let kept =
            serde_json::to_vec(&made).map_err(|error| Unavailable::new(error.to_string()))?;
        self.store
            .put(PERSONAS, persona_id, &kept)
            .map_err(failed)?;
        self.book = Arc::new(book);
        self.publish();
        let digest = Some(made_digest);
        let bare: Vec<usize> = (0..self.members.len())
            .filter(|at| {
                let record = &self.members[*at].record;
                !record.is_janitor
                    && self.members[*at].agent.accepting_work().is_ok()
                    && record.avatar.is_none()
                    && record.avatar_symbol.is_empty()
                    && record.persona.eq_ignore_ascii_case(&name)
            })
            .collect();
        for at in bare {
            let mut record = self.members[at].record.clone();
            record.avatar.clone_from(&digest);
            let (took, _taken) = oneshot::channel();
            self.replace(at, record, took)?;
        }
        self.works
            .hub
            .publish(wire::roster_persona_updated(&name), self.now_ms());
        Ok(Some(name))
    }

    /// The owner removes a persona of his own. Its picture stays where it is kept: an agent
    /// that was made as that persona may still wear it.
    pub(super) fn persona_remove(&mut self, name: &str) -> Result<PersonaRemoval, Unavailable> {
        let [roster, cartesia, gemini] = self.works.telling.owner_tables();
        let owner = Owner {
            roster: &roster,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let mut book = (*self.book).clone();
        let Some(made) = book.delete(&owner, name) else {
            return Ok(PersonaRemoval::Missing);
        };
        if self.owner_of_name(&made.name, "").is_some() {
            return Ok(PersonaRemoval::InUse);
        }
        self.store
            .delete(PERSONAS, &made.persona_id)
            .map_err(|error| Unavailable::new(error.to_string()))?;
        self.book = Arc::new(book);
        self.publish();
        self.works
            .hub
            .publish(wire::roster_personas("persona-deleted"), self.now_ms());
        Ok(PersonaRemoval::Removed)
    }

    /// The agent that has this name, when it is not `except`.
    /// Every persona as the pool reads it, and every member of the fleet as a wearer: what
    /// a contact is chosen against, as they stand in this turn.
    pub(super) fn personas_listed(&self) -> Vec<serde_json::Value> {
        let [named, cartesia, gemini] = self.works.telling.owner_tables();
        self.book.listed(&Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        })
    }

    /// The contact of a launch that asked for one (`agent_spec`, `NeedsContact`): the first
    /// free contact of its tool's pool, or one minted for it, which is written now.
    pub(super) fn contact_of_launch(
        &mut self,
        backend: &str,
        mint: bool,
        catalogue: &VoiceCatalogue,
    ) -> Result<String, NotMade> {
        let pooled = {
            let personas = self.personas_listed();
            let contacts = crate::contacts::contacts_of(&personas);
            let wearers = self.wearers();
            let pool = clarp_kernel::contacts::pool(&contacts, &wearers, backend, "");
            pool.first().map(|name| (*name).to_string())
        };
        if !mint && let Some(name) = pooled {
            return Ok(name);
        }
        match self.mint_contact(backend, catalogue) {
            Ok(Some(name)) => Ok(name),
            Ok(None) => Err(Told::new(409, "contact_pool_empty", "contact_pool_empty").into()),
            Err(why) => Err(NotMade::Refused(why.0)),
        }
    }

    pub(super) fn anonymous_name(&self, backend: &str) -> String {
        let label = match backend {
            "codex" => "Codex",
            "claude" => "Claude",
            "grok" => "Grok",
            "agy" | "agy-acp" => "AGY",
            "opencode" => "OpenCode",
            "deepseek" => "DeepSeek",
            other => other,
        };
        let contacts = self.personas_listed();
        loop {
            let candidate = format!("{label}-{}", ids::hex(2));
            if self.owner_of_name(&candidate, "").is_none()
                && !contacts.iter().any(|contact| {
                    contact["name"]
                        .as_str()
                        .is_some_and(|name| personas::same(name, &candidate))
                })
            {
                return candidate;
            }
        }
    }

    /// The contact `POST /agent-assign` gives the member at `at` with `auto`
    /// (`contact_assignment.assign_contact`): `None` where none could be minted.
    pub(super) fn contact_of_assignment(
        &mut self,
        at: usize,
        fetched: &VoiceCatalogue,
    ) -> Result<Option<String>, Unavailable> {
        let record = self.members[at].record.clone();
        let decided = {
            let personas = self.personas_listed();
            let contacts = crate::contacts::contacts_of(&personas);
            let wearers = self.wearers();
            let agent = clarp_kernel::contacts::Assignee {
                agent_id: &record.agent_id,
                persona: &record.persona,
                backend: &record.backend,
                janitor: record.is_janitor,
            };
            clarp_kernel::contacts::assign("auto", None, Some(agent), &contacts, &wearers)
        };
        match decided {
            Ok(clarp_kernel::contacts::Assigned::Take(name)) => Ok(Some(name)),
            Ok(clarp_kernel::contacts::Assigned::Mint) => {
                self.mint_contact(&record.backend, fetched)
            }
            _ => Ok(None),
        }
    }

    /// A contact minted for an agent of a tool (`contact_minting.mint_contact`): a persona of
    /// the owner's with its tier's first free name, a voice nobody speaks with and the tier's
    /// way of speaking for that name, written now, without telling the apps the personas
    /// changed. Its name; `None` where none was made.
    pub(super) fn mint_contact(
        &mut self,
        backend: &str,
        fetched: &VoiceCatalogue,
    ) -> Result<Option<String>, Unavailable> {
        let personas = self.personas_listed();
        let existing: Vec<String> = personas
            .iter()
            .filter_map(|persona| persona["name"].as_str().map(str::to_string))
            .collect();
        // The names of agents the Host keeps and does not run are taken too.
        let occupied: Vec<String> = self
            .members
            .iter()
            .map(|member| member.record.persona.clone())
            .chain(self.held.iter().map(|kept| kept.persona.clone()))
            .collect();
        let Some((name, tier)) = clarp_kernel::contacts::given_name(backend, &occupied, &existing)
        else {
            return Ok(None);
        };
        let said = PersonaSaid {
            personality: clarp_kernel::contacts::personality(&name, tier).to_string(),
            name,
            ..PersonaSaid::default()
        };
        let made = self.persona_write(None, &said, fetched, false)?;
        Ok(made
            .ok()
            .and_then(|persona| persona["name"].as_str().map(str::to_string)))
    }

    /// Who wears which contact, as the pool reads it: every member, and every agent the Host
    /// keeps and does not run, whose contact is not given to another.
    pub(super) fn wearers(&self) -> Vec<clarp_kernel::contacts::Wearer<'_>> {
        let mut wearers = crate::contacts::wearers_of(
            self.members
                .iter()
                .filter(|member| !member.record.is_oracle_internal)
                .map(|member| &member.record),
        );
        wearers.extend(self.held.iter().map(|kept| clarp_kernel::contacts::Wearer {
            agent_id: &kept.agent_id,
            persona: &kept.persona,
            voice_id: &kept.voice_id,
        }));
        wearers
    }

    /// Who has this name, when it is not `except`: its name and its session. An agent the Host
    /// keeps and does not run has its name too.
    pub(super) fn owner_of_name(&self, name: &str, except: &str) -> Option<crate::kept::Name> {
        let running = self.members.iter().map(|member| &member.record);
        let mut running = running.filter(|record| {
            !record.is_oracle_internal
                && record.agent_id != except
                && roster::same_name(&record.persona, name)
        });
        let named = |record: &AgentRecord| crate::kept::Name {
            agent_id: record.agent_id.clone(),
            session: record.session.clone(),
            persona: record.persona.clone(),
            voice_id: record.voice_id.clone(),
        };
        running.next().map(named).or_else(|| {
            let held = self.held.iter();
            let mut held = held.filter(|kept| roster::same_name(&kept.persona, name));
            held.next().cloned()
        })
    }
}
