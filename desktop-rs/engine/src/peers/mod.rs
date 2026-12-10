//! "Chats from all paired Hosts" (Maxteabag/clarp#651): with the device
//! preference on, the engine also reads every other saved Host it holds a
//! device token for. Each such peer is a whole engine of its own (its token,
//! snapshot, event stream, chats, sends and stops), owned here and pumped
//! with the primary; nothing is relayed between Hosts.
//!
//! The primary stays what it was: new chats, the Oracle, Teams, janitors and
//! Host settings act on it. A peer's chats are addressed as
//! `@<server_id>/<session>` (`clarp_core::all_hosts`), and every per-chat
//! method hands such a chat to its peer (`on_peer!`), so opening, reading,
//! sending, live updates, stopping and per-chat settings all go to the chat's
//! own Host. The chat list (`roster()`) and the attention items merge every
//! Host's; a decision or artifact is answered on the Host that holds it.
//!
//! Off (the default), no peer exists and the engine behaves exactly as
//! before. A Host without a device token is never read.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use clarp_core::all_hosts;
use clarp_core::roster::Roster;
use clarp_core::settings::{Settings, normalized_base_url};
use serde_json::{Value, json};

use crate::{Change, Config, Engine, Message};

/// A peer that could not be reached is tried again this often.
mod merge;

const PEER_RETRY: Duration = Duration::from_secs(20);

pub(crate) struct Peer {
    pub(crate) url: String,
    /// The name the desktop shows for it: its `/server-info` name, else the
    /// saved one, else its address.
    pub(crate) label: String,
    /// Its `server_id`: saved from an earlier run, else once it answered.
    /// Its chats are listed only once this is known.
    pub(crate) server_id: String,
    pub(crate) engine: Box<Engine>,
    /// The primary's open panes and selection on this Host were handed to it.
    handed_over: bool,
    repair: Option<Box<Engine>>,
    /// Its first connect ended (live, or failed): until then the
    /// "<Host> unreachable" note stays quiet for it.
    pub(crate) settled: bool,
}

#[derive(Default)]
pub(crate) struct Peers {
    pub(crate) enabled: bool,
    pub(crate) list: Vec<Peer>,
    /// Saved Hosts whose device token was looked up (or is being looked up).
    looked_up: HashSet<String>,
    /// Saved Hosts the keyring holds a device token for: paired.
    tokens: HashMap<String, String>,
    /// Whether rows show their Host badge, as last applied.
    badges: bool,
    /// Bumped whenever the peers are dropped: older lookups are ignored.
    generation: u64,
    retry_scheduled: bool,
    /// Every Host's agents, while at least one peer is listed.
    pub(crate) merged: Option<Roster>,
    attention: Vec<Value>,
    artifacts: Vec<Value>,
    /// Decision and artifact id -> the server id of the peer that holds it.
    owners: HashMap<String, String>,
    /// Last `(badges, primary_label, [(server_id, data_version)])` merged into
    /// `attention`/`artifacts` so unchanged ticks skip deep-cloning every Host's
    /// Updates lists.
    #[allow(clippy::type_complexity)]
    updates_stamp: Option<(bool, String, Vec<(String, u64)>)>,
    /// The peer (server id) whose turn queue is loaded, and its chat.
    queue_peer: String,
    queue_session: String,
}

impl Engine {
    // ---- routing ---------------------------------------------------------

    /// For a peer chat: Some(its peer engine and its own session), or
    /// Some(None) when that Host is not read. None for the primary's chats.
    pub(crate) fn peer_ref<'s>(&self, session: &'s str) -> Option<Option<(&Engine, &'s str)>> {
        let (server_id, local) = all_hosts::split(session)?;
        Some(self.peers.list.iter().find(|p| p.server_id == server_id).map(|p| (&*p.engine, local)))
    }

    pub(crate) fn peer_mut<'s>(&mut self, session: &'s str) -> Option<Option<(&mut Engine, &'s str)>> {
        let (server_id, local) = all_hosts::split(session)?;
        Some(self.peers.list.iter_mut().find(|p| p.server_id == server_id).map(|p| (&mut *p.engine, local)))
    }

    /// The peer holding a decision or artifact (by its id): one of its
    /// Updates, or an older one its agent's publications listed.
    pub(crate) fn owner_mut(&mut self, id: &str) -> Option<Option<(&mut Engine, &str)>> {
        let server_id = self.owner_server(id)?;
        Some(self.peers.list.iter_mut().find(|p| p.server_id == server_id).map(|p| (&mut *p.engine, "")))
    }

    pub(crate) fn owner_ref(&self, id: &str) -> Option<Option<(&Engine, &str)>> {
        let server_id = self.owner_server(id)?;
        Some(self.peers.list.iter().find(|p| p.server_id == server_id).map(|p| (&*p.engine, "")))
    }

    fn owner_server(&self, id: &str) -> Option<String> {
        if let Some(server_id) = self.peers.owners.get(id) {
            return Some(server_id.clone());
        }
        if self.holds_publication_artifact(id) {
            return None;
        }
        self.peers.list.iter().find(|p| !p.server_id.is_empty() && p.engine.holds_publication_artifact(id)).map(|p| p.server_id.clone())
    }

    /// A peer's publication artifact by its id, its session qualified as
    /// the merged rows' are.
    pub(crate) fn peers_publication_artifact(&self, artifact_id: &str) -> Option<Value> {
        self.peers.list.iter().filter(|p| !p.server_id.is_empty()).find_map(|peer| {
            let mut row = peer.engine.held_publication_artifact(artifact_id)?;
            if let Some(object) = row.as_object_mut()
                && let Some(session) = object.get("session").and_then(Value::as_str).filter(|s| !s.is_empty())
            {
                let qualified = all_hosts::qualify(&peer.server_id, session);
                object.insert("session".into(), json!(qualified));
            }
            Some(row)
        })
    }

    /// The peer whose turn queue is loaded.
    pub(crate) fn queue_peer_mut(&mut self) -> Option<Option<(&mut Engine, &str)>> {
        if self.peers.queue_peer.is_empty() {
            return None;
        }
        let server_id = self.peers.queue_peer.clone();
        Some(self.peers.list.iter_mut().find(|p| p.server_id == server_id).map(|p| (&mut *p.engine, "")))
    }

    pub(crate) fn queue_peer_ref(&self) -> Option<Option<(&Engine, &str)>> {
        if self.peers.queue_peer.is_empty() {
            return None;
        }
        Some(self.peers.list.iter().find(|p| p.server_id == self.peers.queue_peer).map(|p| (&*p.engine, "")))
    }

    /// A turn queue is loaded for `session`: on its peer, or here.
    pub(crate) fn note_queue_host(&mut self, session: &str) {
        match all_hosts::split(session) {
            Some((server_id, _)) => {
                self.peers.queue_peer = server_id.to_owned();
                self.peers.queue_session = session.to_owned();
            }
            None => {
                self.peers.queue_peer.clear();
                self.peers.queue_session.clear();
            }
        }
    }

    pub(crate) fn queue_peer_session(&self) -> Option<&str> {
        (!self.peers.queue_peer.is_empty()).then_some(self.peers.queue_session.as_str())
    }

    /// The chat is on a peer this engine reads (or may read once it is
    /// found): the primary keeps it selected or open instead of replacing it.
    pub(crate) fn reads_peer_session(&self, session: &str) -> bool {
        all_hosts::is_peer_session(session) && !self.peer && self.all_hosts()
    }

    /// Opens a peer's chat: this engine selects it (panes, Ctrl+R), its own
    /// Host opens it. False for the primary's chats.
    pub(crate) fn select_on_peer(&mut self, session: &str) -> bool {
        let Some((server_id, local)) = all_hosts::split(session) else {
            // A primary chat: no peer has a chat open any more.
            for peer in &mut self.peers.list {
                peer.engine.selected.clear();
            }
            return false;
        };
        self.waiting_for_session_choice = false;
        if self.selected != session {
            self.selected = session.to_owned();
            self.changes.push(Change::Selection);
            if self.panes.tree.active_session() != session {
                self.with_panes(|panes| panes.set_active_session(session));
            }
        }
        for peer in &mut self.peers.list {
            if peer.server_id == server_id {
                peer.engine.select(local);
            } else {
                peer.engine.selected.clear();
            }
        }
        true
    }

    // ---- the switch --------------------------------------------------------

    /// Whether "Show chats from all Hosts" is on.
    pub fn all_hosts(&self) -> bool {
        self.settings.boolean(all_hosts::SETTING, false)
    }

    /// Turns "Show chats from all Hosts" on or off (a device preference).
    pub fn set_all_hosts(&mut self, on: bool) {
        if self.all_hosts() != on {
            self.settings.set(all_hosts::SETTING, on);
            self.changes.push(Change::Preferences);
        }
        self.apply_all_hosts();
    }

    /// Starts or stops reading the peers as the preference says (also after
    /// the settings file changed), and looks for newly saved Hosts.
    pub(crate) fn apply_all_hosts(&mut self) {
        let on = !self.peer && self.all_hosts();
        if on != self.peers.enabled {
            self.peers.enabled = on;
            if !on {
                self.drop_peers();
            }
            self.changes.extend([Change::Roster, Change::Updates, Change::RosterFreshness]);
        }
        self.look_up_pairings();
        self.create_peers();
        self.apply_badges();
    }

    /// The primary changed: every peer is found again.
    pub(crate) fn restart_peers(&mut self) {
        if self.peer {
            return;
        }
        if self.peers.enabled {
            self.drop_peers();
        }
        self.look_up_pairings();
        self.create_peers();
        self.apply_badges();
    }

    fn drop_peers(&mut self) {
        self.peers.generation += 1;
        self.peers.retry_scheduled = false;
        for mut peer in std::mem::take(&mut self.peers.list) {
            peer.engine.shutdown();
        }
        self.peers.merged = None;
        self.peers.attention.clear();
        self.peers.artifacts.clear();
        self.peers.owners.clear();
        self.peers.queue_peer.clear();
        self.peers.queue_session.clear();
        self.changes.extend([Change::Roster, Change::Updates]);
        // A peer's chat cannot stay open without its Host.
        if all_hosts::is_peer_session(&self.selected) {
            self.selected.clear();
            self.changes.push(Change::Selection);
            if let Some(first) = self.roster.first_session().map(str::to_owned) {
                self.select(&first);
            }
        }
    }

    /// Looks up the device token of every saved Host not looked up yet,
    /// whether or not the option is on: a Host counts as paired exactly when
    /// the keyring holds one for it (the Host badges count pairings).
    pub(crate) fn look_up_pairings(&mut self) {
        if self.peer {
            return;
        }
        let generation = self.peers.generation;
        for host in clarp_core::hosts::list(&self.settings) {
            if host.url == self.base_url || !self.peers.looked_up.insert(host.url.clone()) {
                continue;
            }
            if !self.keyring {
                // Checks and tests: no keyring, so CLARP_PEER_TOKEN (when
                // set) stands for every saved Host's device token.
                let token = std::env::var("CLARP_PEER_TOKEN").unwrap_or_default();
                self.peer_credential(&host.url, token, generation);
                continue;
            }
            let backend = clarp_net::credentials::Backend::from_settings(&self.settings);
            let (sender, wake, base) = (self.sender.clone(), self.wake.clone(), host.url.clone());
            self.runtime.spawn(async move {
                let token = backend.lookup(&base).await;
                if sender.send(Message::PeerCredential { base, token, generation }).is_ok() {
                    wake();
                }
            });
        }
    }

    pub(crate) fn peer_credential(&mut self, base: &str, token: String, _generation: u64) {
        let base = normalized_base_url(base);
        let token = token.trim().to_owned();
        if token.is_empty() {
            self.peers.tokens.remove(&base);
        } else {
            self.peers.tokens.insert(base, token);
        }
        self.create_peers();
        self.apply_badges();
    }

    /// "Show the Host on each chat" (on unless set off).
    pub fn host_badges_setting(&self) -> bool {
        self.settings.boolean(all_hosts::BADGES_SETTING, true)
    }

    pub fn set_host_badges_setting(&mut self, on: bool) {
        if self.host_badges_setting() != on {
            self.settings.set(all_hosts::BADGES_SETTING, on);
            self.changes.push(Change::Preferences);
        }
        self.apply_badges();
    }

    /// How many Hosts this desktop has saved: the primary and every other
    /// saved Host, one per server id (paired or not, as on iOS).
    pub fn saved_host_count(&self) -> usize {
        let mut seen: Vec<String> = vec![self.base_url.clone()];
        if !self.server_id.is_empty() {
            seen.push(self.server_id.clone());
        }
        let mut count = 1;
        for host in clarp_core::hosts::list(&self.settings) {
            if host.url == self.base_url {
                continue;
            }
            let identity = if host.server_id.is_empty() { host.url.clone() } else { host.server_id.clone() };
            if !seen.contains(&identity) {
                seen.push(identity);
                count += 1;
            }
        }
        count
    }

    /// Whether rows and chat headers name their Host: the setting is on and
    /// this desktop has saved more than one Host (#651; iOS counts saved
    /// Hosts, AllHostsReading.swift).
    pub fn host_badges(&self) -> bool {
        !self.peer && self.host_badges_setting() && self.saved_host_count() > 1
    }

    /// The first launch of a build with the option switches "Chats from all
    /// paired Hosts" on once when more than one Host is saved, never again.
    /// Not while the saved Hosts cannot be read (none listed): it waits for
    /// a launch that can read them.
    pub fn default_all_hosts_once(&mut self) {
        if self.peer || self.settings.boolean(all_hosts::DEFAULTED_SETTING, false) {
            return;
        }
        if clarp_core::hosts::list(&self.settings).is_empty() {
            return;
        }
        if self.saved_host_count() > 1 && !self.all_hosts() {
            self.settings.set(all_hosts::SETTING, true);
            self.changes.push(Change::Preferences);
        }
        self.settings.set(all_hosts::DEFAULTED_SETTING, true);
    }

    /// The rows are rebuilt when whether they show badges changed.
    pub(crate) fn apply_badges(&mut self) {
        let shown = self.host_badges();
        if shown != self.peers.badges {
            self.peers.badges = shown;
            self.rebuild_merged();
            self.changes.push(Change::Roster);
        }
    }

    /// The badge a chat's row and header show ("" for none): its Host's
    /// name as this desktop shows it, or where a moved agent lives now.
    pub fn host_badge(&self, session: &str) -> String {
        if self.peers.merged.is_some() {
            return self.roster().find(session).map(|a| a.host.clone()).unwrap_or_default();
        }
        if !self.host_badges() {
            return String::new();
        }
        let Some(agent) = self.roster.find(session) else { return String::new() };
        let listed = [self.server_id.as_str()];
        all_hosts::badge(agent, &self.primary_label(), &listed, false, true)
    }

    /// Starts a peer for every paired saved Host not read yet, while the
    /// option is on.
    fn create_peers(&mut self) {
        if !self.peers.enabled || self.peer {
            return;
        }
        let paired: Vec<(String, String)> = clarp_core::hosts::list(&self.settings)
            .into_iter()
            .filter_map(|h| self.peers.tokens.get(&h.url).map(|t| (h.url.clone(), t.clone())))
            .collect();
        for (base, token) in paired {
            self.start_peer(&base, &token);
        }
    }

    fn start_peer(&mut self, base: &str, token: &str) {
        let base = base.to_owned();
        if base == self.base_url || self.peers.list.iter().any(|p| p.url == base) {
            return;
        }
        let Some(saved) = clarp_core::hosts::list(&self.settings).into_iter().find(|h| h.url == base) else { return };
        if !saved.server_id.is_empty() && (saved.server_id == self.server_id || self.peers.list.iter().any(|p| p.server_id == saved.server_id)) {
            return;
        }
        let mut engine = self.peer_engine(&base, token, &saved.server_id);
        engine.start();
        eprintln!("Engine: reading {} as a peer Host ({})", saved.label(), base);
        self.peers.list.push(Peer { url: base, label: saved.label(), server_id: saved.server_id.clone(), engine: Box::new(engine), handed_over: false, repair: None, settled: false });
        let index = self.peers.list.len() - 1;
        if !saved.server_id.is_empty() {
            self.hand_over(index);
        }
        self.schedule_peer_retry();
        self.rebuild_merged();
        self.changes.extend([Change::Roster, Change::RosterFreshness]);
    }

    fn peer_engine(&self, base: &str, token: &str, server_id: &str) -> Engine {
        // The peer's preferences are the primary's (activity, narration,
        // themes), held in memory: it never writes the settings file.
        let mut settings = Settings::in_memory();
        for (key, value) in self.settings.values() {
            if !key.starts_with("composerDrafts/") {
                settings.set(key, value.clone());
            }
        }
        let config = Config {
            base_url: base.to_owned(),
            token: token.to_owned(),
            settings,
            workspace_store: None,
            keyring: false,
            transcript_cache: self.transcript_cache.as_ref().map(|c| c.root().to_path_buf()),
            form_events: None,
        };
        let mut engine = Engine::build(config, self.runtime.clone(), self.wake.clone());
        engine.peer = true;
        if !server_id.is_empty() {
            engine.cache_key = format!("clarp-server:{server_id}");
        }
        engine
    }

    /// Validate a replacement connection separately so a failed edit leaves the
    /// paired Host, its cached chats and the current primary stream intact.
    pub fn repair_peer(&mut self, original: &str, url: &str, secret: &str, pair: bool) {
        let Some(index) = self.peers.list.iter().position(|p| p.url == original) else { return };
        let url = normalized_base_url(url);
        let mut candidate = self.peer_engine(&url, "", "");
        candidate.repair_identity = Some(self.peers.list[index].server_id.clone());
        if url == self.base_url || self.peers.list.iter().any(|p| p.url == url && p.url != original) {
            // i18n: connection dialog, validation error when a replacement address belongs to another saved Host
            candidate.set_error(&clarp_core::tr!("Another Host already uses this address."));
        } else if pair {
            candidate.pair_device(&url, secret);
        } else {
            let token = if secret.is_empty() && url == original { &self.peers.list[index].engine.token } else { secret };
            candidate.token = token.to_owned();
            candidate.reconnect();
        }
        self.peers.list[index].repair = Some(Box::new(candidate));
        self.changes.push(Change::Connection);
    }

    pub fn repair_state(&self, target: &str) -> Option<(&str, &str)> {
        let peer = self.peers.list.iter().find(|p| p.url == target)?;
        let engine = peer.repair.as_deref().unwrap_or(&peer.engine);
        Some((engine.connection_state(), engine.error()))
    }

    pub fn cancel_peer_repair(&mut self, original: &str) {
        if let Some(peer) = self.peers.list.iter_mut().find(|p| p.url == original) {
            peer.repair = None;
        }
    }

    fn pump_peer_repairs(&mut self) {
        let mut renamed = Vec::new();
        for peer in &mut self.peers.list {
            let Some(candidate) = &mut peer.repair else { continue };
            if candidate.pump().is_empty() { continue; }
            self.changes.push(Change::Connection);
            if candidate.connection_state() != "live" { continue; }
            let mut accepted = peer.repair.take().expect("live repair candidate");
            accepted.repair_identity = None;
            self.changes.push(Change::PeerRepaired(peer.url.clone()));
            if !peer.server_id.is_empty() && peer.server_id != accepted.server_id {
                renamed.push((peer.server_id.clone(), accepted.server_id.clone()));
            }
            let new_url = accepted.base_url.clone();
            if peer.url != new_url {
                clarp_core::hosts::forget(&mut self.settings, &peer.url);
                clarp_core::hosts::remember(&mut self.settings, &new_url, &peer.label);
                clarp_core::hosts::set_identity(&mut self.settings, &new_url, &peer.label, &accepted.server_id);
                self.peers.tokens.remove(&peer.url);
                self.peers.looked_up.remove(&peer.url);
                self.peers.looked_up.insert(new_url.clone());
            }
            self.peers.tokens.insert(new_url.clone(), accepted.token.clone());
            // Persist the credential only after the replacement identified itself.
            accepted.keyring = self.keyring;
            accepted.keep_working_token();
            peer.url = new_url;
            peer.server_id = accepted.server_id.clone();
            peer.handed_over = false;
            accepted.changes.push(Change::ServerInfo);
            peer.engine = accepted;
            self.changes.extend([Change::Roster, Change::Hosts]);
        }
        for (old, new) in renamed {
            self.with_panes(|tree| tree.remap_peer_sessions(&old, &new));
        }
    }

    pub fn switch_to_host_content(&mut self, url: &str) {
        let session = if url == self.base_url {
            self.roster.first_session().map(str::to_owned)
        } else {
            self.peers.list.iter().find(|p| p.url == url).and_then(|p|
                p.engine.roster.first_session().map(|s| all_hosts::qualify(&p.server_id, s)))
        };
        if let Some(session) = session {
            self.select(&session);
        } else if url != self.base_url {
            self.connect_to_server(url, "");
        } else {
            self.selected.clear();
            self.with_panes(|panes| panes.set_active_session(""));
            self.changes.push(Change::Selection);
        }
    }

    /// The primary's selection and open panes on this peer's Host are its.
    pub(super) fn hand_over(&mut self, index: usize) {
        let server_id = self.peers.list[index].server_id.clone();
        if server_id.is_empty() || std::mem::replace(&mut self.peers.list[index].handed_over, true) {
            return;
        }
        let shown: Vec<String> = self
            .panes
            .tree
            .visible_sessions()
            .into_iter()
            .filter(|s| all_hosts::split(s).is_some_and(|(id, _)| id == server_id))
            .map(str::to_owned)
            .collect();
        let selected = self.selected.clone();
        let engine = &mut self.peers.list[index].engine;
        engine.live.shown = shown.iter().filter_map(|s| all_hosts::split(s)).map(|(_, local)| local.to_owned()).collect();
        for session in &shown {
            if *session != selected {
                engine.open_log(all_hosts::split(session).map_or("", |(_, l)| l));
            }
        }
        if let Some((id, local)) = all_hosts::split(&selected)
            && id == server_id
        {
            engine.select(local);
        }
    }

    pub(super) fn schedule_peer_retry(&mut self) {
        if !std::mem::replace(&mut self.peers.retry_scheduled, true) {
            self.after(PEER_RETRY, Message::PeersDue(self.peers.generation));
        }
    }

    /// Peers that could not be reached connect again, without slowing the
    /// others (each has its own requests and stream).
    pub(crate) fn peers_due(&mut self, generation: u64) {
        if generation != self.peers.generation {
            return;
        }
        self.peers.retry_scheduled = false;
        if !self.peers.enabled {
            return;
        }
        for peer in &mut self.peers.list {
            if matches!(peer.engine.connection_state(), "offline") {
                peer.engine.reconnect();
            }
        }
        self.create_peers();
        self.schedule_peer_retry();
    }

    /// A preference changed: the peers read it too.
    pub(crate) fn share_preferences_with_peers(&mut self) {
        let values: Vec<(String, Value)> =
            self.settings.values().iter().filter(|(k, _)| !k.starts_with("composerDrafts/")).map(|(k, v)| (k.clone(), v.clone())).collect();
        for peer in &mut self.peers.list {
            for (key, value) in &values {
                if peer.engine.settings.get(key) != Some(value) {
                    peer.engine.settings.set(key, value.clone());
                }
            }
            for key in [clarp_core::modules::PRESET_KEY, clarp_core::modules::ENABLED_KEY] {
                if self.settings.get(key).is_none() && peer.engine.settings.get(key).is_some() {
                    peer.engine.settings.remove(key);
                }
            }
            peer.engine.reload_preferences();
        }
    }

    // ---- pumping -------------------------------------------------------------

}
