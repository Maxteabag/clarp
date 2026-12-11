use std::collections::HashMap;

use clarp_core::all_hosts::{self, HostRoster};
use clarp_core::roster::Roster;
use serde_json::{Value, json};

use super::Peer;
use crate::{Change, Engine};

impl Engine {
    /// Applies what the peers received, as changes of the merged view.
    pub(crate) fn pump_peers(&mut self) {
        self.pump_peer_repairs();
        let roster_change = |c: &Change| matches!(c, Change::Roster | Change::Archive | Change::Connection | Change::ServerInfo);
        let mut roster_changed = self.changes.iter().any(roster_change);
        let mut updates_changed = self.changes.contains(&Change::Updates);
        if !self.peer && self.changes.iter().any(|c| matches!(c, Change::Hosts | Change::ServerInfo)) {
            // A Host saved, forgotten or identified: the pairings may differ.
            self.look_up_pairings();
            self.create_peers();
            self.apply_badges();
        }
        if self.peers.list.is_empty() {
            if roster_changed && self.peers.merged.is_some() {
                self.rebuild_merged();
            }
            return;
        }
        let mut out = Vec::new();
        let mut identified = Vec::new();
        let mut chat_views = Vec::new();
        let badges = self.peers.badges;
        for (index, peer) in self.peers.list.iter_mut().enumerate() {
            let changes = peer.engine.pump();
            if peer.engine.connection_state() != "connecting" {
                peer.settled = true;
            }
            // What the peer's Host said of a chat's view (#702): the
            // primary keeps every chat's own choice and its error line.
            chat_views.extend(peer.engine.qualified_chat_view_outcomes(&peer.server_id));
            for change in changes {
                if change == Change::ServerInfo {
                    let (id, name) = (peer.engine.server_id().to_owned(), peer.engine.server_name().to_owned());
                    if peer.label.is_empty() || peer.label == peer.url {
                        peer.label = name;
                    }
                    if !id.is_empty() && id != peer.server_id {
                        peer.server_id = id;
                    }
                    identified.push(index);
                }
                let server_id = peer.server_id.as_str();
                let q = |session: String| if session.is_empty() || server_id.is_empty() { session } else { all_hosts::qualify(server_id, &session) };
                match change {
                    Change::Conversation(s) => out.push(Change::Conversation(q(s))),
                    Change::Live(s) => out.push(Change::Live(q(s))),
                    Change::Composer(s) => out.push(Change::Composer(q(s))),
                    Change::Queue(s) => out.push(Change::Queue(q(s))),
                    Change::Stopped(s) => out.push(Change::Stopped(q(s))),
                    Change::AgentMutated(s) => out.push(Change::AgentMutated(q(s))),
                    Change::AssignmentSucceeded(s) => out.push(Change::AssignmentSucceeded(q(s))),
                    Change::AssignmentRequested { session, automatic } => out.push(Change::AssignmentRequested { session: q(session), automatic }),
                    Change::Notification(mut popup) => {
                        if badges {
                            popup.title = all_hosts::titled(&popup.title, &peer.label);
                        }
                        popup.session = q(popup.session);
                        out.push(Change::Notification(popup))
                    }
                    Change::NotificationRead(s, host, target) => out.push(Change::NotificationRead(q(s), host, target)),
                    Change::NotificationSettings => out.push(Change::NotificationSettings),
                    Change::Roster | Change::Archive | Change::Connection | Change::ServerInfo | Change::Error | Change::Rooms => {
                        roster_changed = true
                    }
                    Change::RosterFreshness => out.push(Change::RosterFreshness),
                    Change::Updates => updates_changed = true,
                    Change::Processes | Change::Avatars | Change::Media | Change::Publications | Change::Search | Change::Narrator | Change::LoadedSkills => out.push(change),
                    // The primary's alone: its selection, panes, saved Hosts,
                    // audio endpoint, voice, launch, Teams and settings.
                    _ => {}
                }
            }
        }
        self.changes.extend(out);
        self.settle_chat_views(chat_views);
        let had_identified = !identified.is_empty();
        for index in identified {
            self.peer_identified(index);
        }
        let dropped = self.drop_duplicate_peers();
        let need_full = had_identified || dropped || (self.peers.merged.is_none() && (roster_changed || updates_changed));
        if need_full {
            roster_changed = true;
            updates_changed = true;
        }
        if roster_changed {
            self.rebuild_merged_roster();
            self.changes.extend([Change::Roster, Change::RosterFreshness]);
        }
        if updates_changed {
            self.rebuild_merged_updates();
            self.changes.push(Change::Updates);
        }
    }

    /// A peer answered `/server-info`: its name and server id are saved
    /// (in place: reading it does not make it the most recent Host).
    fn peer_identified(&mut self, index: usize) {
        let Some(peer) = self.peers.list.get(index) else { return };
        let (url, name, id) = (peer.url.clone(), peer.engine.server_name().to_owned(), peer.server_id.clone());
        let mode = peer.engine.host_mode().as_str();
        let org_name = peer.engine.managed_org_name().unwrap_or("").to_owned();
        let before = clarp_core::hosts::list(&self.settings);
        clarp_core::hosts::set_identity(&mut self.settings, &url, &name, &id);
        clarp_core::hosts::set_mode(&mut self.settings, &url, mode, &org_name);
        if clarp_core::hosts::list(&self.settings) != before {
            self.changes.push(Change::Hosts);
        }
        let label = self.label_of(&url, &name);
        self.peers.list[index].label = label;
        self.hand_over(index);
    }

    /// The same Host saved under two addresses is read once: by server id.
    fn drop_duplicate_peers(&mut self) -> bool {
        let mut seen: Vec<String> = vec![self.server_id.clone()];
        let mut index = 0;
        let mut dropped = false;
        while index < self.peers.list.len() {
            let id = self.peers.list[index].server_id.clone();
            if !id.is_empty() && seen.contains(&id) {
                let mut peer = self.peers.list.remove(index);
                eprintln!("Engine: {} is the same Host as one already read; not reading it twice", peer.url);
                peer.engine.shutdown();
                dropped = true;
                continue;
            }
            seen.push(id);
            index += 1;
        }
        dropped
    }

    /// Whether a peer can be reached now (its rows show offline otherwise).
    fn reachable(engine: &Engine) -> bool {
        engine.roster.transport_available() && !matches!(engine.connection_state(), "offline" | "reconnecting" | "unauthorized")
    }

    /// The name this desktop shows for a pairing (`SavedHost::label`): the
    /// saved name, else `fallback` (its `/server-info` name), else its address.
    fn label_of(&self, url: &str, fallback: &str) -> String {
        let saved = clarp_core::hosts::list(&self.settings).into_iter().find(|h| h.url == url);
        match saved {
            Some(host) if !host.name.is_empty() => host.label(),
            _ if !fallback.is_empty() => fallback.to_owned(),
            _ => clarp_core::hosts::SavedHost { url: url.to_owned(), ..Default::default() }.label(),
        }
    }

    /// What the primary's rows say about their Host.
    pub(crate) fn primary_label(&self) -> String {
        self.label_of(&self.base_url, &self.server_name)
    }

    /// Rebuilds the merged chat list and attention items from every Host.
    pub(crate) fn rebuild_merged(&mut self) {
        self.rebuild_merged_roster();
        self.rebuild_merged_updates();
    }

    fn rebuild_merged_roster(&mut self) {
        let listed: Vec<&Peer> = self.peers.list.iter().filter(|p| !p.server_id.is_empty()).collect();
        if !self.peers.enabled || listed.is_empty() {
            self.peers.merged = None;
            self.peers.attention.clear();
            self.peers.artifacts.clear();
            self.peers.owners.clear();
            self.peers.updates_stamp = None;
            return;
        }
        let label = self.primary_label();
        let mut hosts = vec![HostRoster { server_id: &self.server_id, label: &label, agents: self.roster.agents(), reachable: self.roster.transport_available() }];
        hosts.extend(listed.iter().map(|p| HostRoster {
            server_id: &p.server_id,
            label: &p.label,
            agents: p.engine.roster.agents(),
            reachable: Self::reachable(&p.engine),
        }));
        self.peers.merged = Some(Roster::from_agents(all_hosts::merge(&hosts, self.peers.badges)));
    }

    fn rebuild_merged_updates(&mut self) {
        let listed: Vec<&Peer> = self.peers.list.iter().filter(|p| !p.server_id.is_empty()).collect();
        if !self.peers.enabled || listed.is_empty() {
            self.peers.attention.clear();
            self.peers.artifacts.clear();
            self.peers.owners.clear();
            self.peers.updates_stamp = None;
            return;
        }
        let label = self.primary_label();
        let badges = self.peers.badges;
        let mut versions = Vec::with_capacity(listed.len() + 1);
        versions.push((self.server_id.clone(), self.updates.data_version()));
        for peer in &listed {
            versions.push((peer.server_id.clone(), peer.engine.updates.data_version()));
        }
        let stamp = (badges, label.clone(), versions);
        if self.peers.updates_stamp.as_ref() == Some(&stamp) {
            return;
        }
        // Attention and artifacts: each names its Host; a peer's sessions
        // are qualified like its rows, and its ids remember their Host.
        let mut owners = HashMap::new();
        let tag = |items: &[Value], server_id: &str, label: &str, peer: bool, owners: &mut HashMap<String, String>| -> Vec<Value> {
            items
                .iter()
                .map(|item| {
                    let mut item = item.clone();
                    if let Some(object) = item.as_object_mut() {
                        if badges {
                            object.insert("host".into(), json!(label));
                        }
                        if peer {
                            for key in ["decision_id", "artifact_id", "id"] {
                                if let Some(id) = object.get(key).and_then(Value::as_str).filter(|id| !id.is_empty()) {
                                    owners.insert(id.to_owned(), server_id.to_owned());
                                }
                            }
                            if let Some(id) = object.get("decision").and_then(|d| d.get("decision_id")).and_then(Value::as_str).filter(|id| !id.is_empty()) {
                                owners.insert(id.to_owned(), server_id.to_owned());
                            }
                            if let Some(session) = object.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                let qualified = all_hosts::qualify(server_id, session);
                                object.insert("session".into(), json!(qualified));
                            }
                        }
                    }
                    item
                })
                .collect()
        };
        let mut attention = tag(self.updates.attention(), &self.server_id, &label, false, &mut owners);
        let mut artifacts = tag(self.updates.artifacts(), &self.server_id, &label, false, &mut owners);
        for peer in &listed {
            attention.extend(tag(peer.engine.updates.attention(), &peer.server_id, &peer.label, true, &mut owners));
            artifacts.extend(tag(peer.engine.updates.artifacts(), &peer.server_id, &peer.label, true, &mut owners));
        }
        self.peers.attention = attention;
        self.peers.artifacts = artifacts;
        self.peers.owners = owners;
        self.peers.updates_stamp = Some(stamp);
    }

    /// The attention items shown: every Host's while peers are listed.
    pub(crate) fn merged_attention(&self) -> Option<&[Value]> {
        self.peers.merged.as_ref().map(|_| self.peers.attention.as_slice())
    }

    pub(crate) fn merged_artifacts(&self) -> Option<&[Value]> {
        self.peers.merged.as_ref().map(|_| self.peers.artifacts.as_slice())
    }

    /// The quiet line for peers that cannot be reached ("workstation
    /// unreachable"); empty when every Host answers or the option is off.
    /// Only while more than one Host is listed (a single Host keeps the
    /// app's own connection banner), and a Host still connecting is quiet.
    pub fn unreachable_hosts_note(&self) -> String {
        if self.peers.merged.is_none() {
            return String::new();
        }
        let labels: Vec<&str> = self
            .peers
            .list
            .iter()
            .filter(|p| p.settled && !Self::reachable(&p.engine))
            .map(|p| p.label.as_str())
            .collect();
        all_hosts::unreachable_note(&labels)
    }

    /// The peers' Updates lists reload with the primary's.
    pub(crate) fn peers_load_updates(&mut self, forced: bool) {
        for peer in &mut self.peers.list {
            if forced {
                peer.engine.load_updates();
            } else {
                peer.engine.poll_updates();
            }
        }
    }

    pub(crate) fn peers_release_explanation_view(&mut self, owner: u64) {
        for peer in &mut self.peers.list {
            peer.engine.release_explanation_view(owner);
        }
    }

    /// Server ids of the Hosts read as peers, with their names (checks).
    pub fn peer_hosts(&self) -> Vec<(String, String)> {
        self.peers.list.iter().map(|p| (p.server_id.clone(), p.label.clone())).collect()
    }
}
