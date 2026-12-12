use clarp_core::json::{self, Object};
use clarp_core::protocol::display_name;
use clarp_core::tr;
use serde_json::{Value, json};

use crate::{Change, Engine};
use super::{TerminalCommand, TerminalLauncher, terminal_bridge};

// i18n-screen: errors

impl Engine {
    fn post_agent_setting(&mut self, session: &str, path: &str, body: Value) {
        self.api.post_json(&format!("agent-setting:{session}"), path, body, None);
    }

    pub fn release_agent(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.release_agent(local));
        if session.is_empty() {
            return;
        }
        let path = format!("/agents/{}", clarp_core::endpoint::percent_encode_segment(session));
        self.api.delete(&format!("agent-release:{session}"), &path);
    }

    pub fn set_agent_heartbeat(&mut self, session: &str, enabled: bool) {
        on_peer!(self.peer_mut(session), |engine, local| engine.set_agent_heartbeat(local, enabled));
        if !self.module_enabled(clarp_core::modules::ClarpModule::Janitors) {
            return;
        }
        self.post_agent_setting(session, "/agent-heartbeat", json!({"session": session, "heartbeat_enabled": enabled}));
    }

    pub fn set_agent_push_muted(&mut self, session: &str, muted: bool) {
        on_peer!(self.peer_mut(session), |engine, local| engine.set_agent_push_muted(local, muted));
        self.post_agent_setting(session, "/agent-mute", json!({"session": session, "muted": muted}));
    }

    /// Display name only: session and agent ids are stable, so the chat and
    /// every pairing survive a rename.
    pub fn rename_agent(&mut self, session: &str, name: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.rename_agent(local, name));
        let name = name.trim();
        if session.is_empty() || name.is_empty() {
            return;
        }
        self.post_agent_setting(session, "/agent-rename", json!({"session": session, "name": name}));
    }

    pub fn archive_agent(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.archive_agent(local));
        self.set_agent_archived(session, true);
    }

    pub fn set_agent_archived(&mut self, session: &str, archived: bool) {
        on_peer!(self.peer_mut(session), |engine, local| engine.set_agent_archived(local, archived));
        self.note_archive_mutation(session, archived);
        self.post_agent_setting(session, "/agent-archive", json!({"session": session, "archived": archived}));
    }

    pub fn set_schedule_enabled(&mut self, schedule_id: &str, enabled: bool) {
        if !self.module_enabled(clarp_core::modules::ClarpModule::Janitors) {
            return;
        }
        let id = schedule_id.trim();
        if !id.is_empty() {
            self.api.post_json("schedule-toggle:", "/agent-schedules/toggle", json!({"schedule_id": id, "enabled": enabled}), None);
        }
    }

    pub fn set_agent_llm(&mut self, session: &str, model: &str, effort: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.set_agent_llm(local, model, effort));
        let tier_effort;
        let effort = if self.roster.find(session).is_some_and(|agent| self.uses_tiers(session, &agent.backend)) {
            if !self.session_tiers(session).iter().any(|tier| tier.id == model) {
                return;
            }
            tier_effort = self.tier_effort(session, model, effort);
            &tier_effort
        } else {
            effort
        };
        self.post_agent_setting(session, "/agent-llm", json!({"session": session, "model": model, "effort": effort}));
    }

    pub fn compact_session(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.compact_session(local));
        self.post_agent_setting(session, "/compact", json!({"session": session}));
    }

    pub fn set_agent_mcp(&mut self, session: &str, servers: &[String]) {
        on_peer!(self.peer_mut(session), |engine, local| engine.set_agent_mcp(local, servers));
        self.post_agent_setting(session, "/agent-mcp", json!({"session": session, "mcp_servers": servers}));
    }

    /// Sends a failed message again under its own id, in place, so the Host
    /// launches it once (or answers a started one without a second turn).
    pub fn retry_failed_message(&mut self, session: &str, message_id: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.retry_failed_message(local, message_id));
        self.resend_failed(session, message_id);
    }

    /// The selected chat's newest failed message, sent again.
    pub fn retry_latest_failed_message(&mut self) {
        if self.selected.is_empty() || self.sending {
            return;
        }
        let failed = self
            .conversation(&self.selected)
            .and_then(|c| c.rows().iter().rev().find(|r| r.delivery_failed).map(|r| r.id.clone()));
        if let Some(id) = failed {
            let session = self.selected.clone();
            self.retry_failed_message(&session, &id);
        }
    }

    // ---- contact assignment ----------------------------------------------------------

    pub fn assignment_contacts(&self) -> &[Value] {
        &self.launch.assignment_contacts
    }

    pub fn load_assignment_contacts(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.load_assignment_contacts(local));
        self.launch.assignment_session = session.to_owned();
        self.launch.assignment_contacts.clear();
        self.changes.push(Change::Launch);
        self.api.post_json(&format!("assignment-options:{session}"), "/agent-assign", json!({"session": session, "mode": "options"}), None);
    }

    /// Asks the UI to offer contact assignment for a chat.
    pub fn request_contact_assignment(&mut self, session: &str, automatic: bool) {
        on_peer!(self.peer_mut(session), |engine, local| engine.request_contact_assignment(local, automatic));
        self.changes.push(Change::AssignmentRequested { session: session.to_owned(), automatic });
    }

    pub fn assign_contact(&mut self, session: &str, mode: &str, name: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.assign_contact(local, mode, name));
        if session.is_empty() || !self.connected {
            // i18n: error banner: assigning a contact needs a connected Host and a chosen agent
            self.set_error(&tr!("Connect and select an agent before assigning a contact"));
            return;
        }
        self.set_error("");
        self.api.post_json(&format!("agent-assignment:{session}"), "/agent-assign", json!({"session": session, "mode": mode, "name": name}), None);
    }

    // ---- the agent terminal ----------------------------------------------------------

    /// Replaces how terminal commands run (tests, other desktops).
    pub fn set_terminal_launcher(&mut self, launcher: TerminalLauncher) {
        self.launch.terminal = launcher;
    }

    /// The agent's working directory on this desktop, when it exists here.
    pub fn local_agent_directory(&self, session: &str) -> Option<std::path::PathBuf> {
        on_peer!(self.peer_ref(session), |engine, local| engine.local_agent_directory(local));
        let path = self.roster.find(session).map(|a| a.working_directory.clone()).unwrap_or_default();
        let canonical = std::fs::canonicalize(&path).ok().filter(|_| !path.is_empty())?;
        canonical.is_dir().then_some(canonical)
    }

    /// Opens the agent's terminal in the default terminal: this desktop's
    /// binary as the bridge to the Host's `GET /terminal/<session>`, where
    /// the Host runs the agent's CLI on its conversation. The Host refuses it
    /// while a turn of the agent runs and holds the agent's turns while it is
    /// open, so the conversation has one writer; the bridge shows a refusal.
    /// A peer's chat opens on its own Host.
    pub fn open_agent_terminal(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.open_agent_terminal(local));
        let Some(agent) = self.roster.find(session).cloned() else { return };
        let Some(bridge) = terminal_bridge() else {
            // i18n: error banner: the agent's terminal could not open
            self.set_error(&tr!("Could not find this desktop's own program to open the terminal"));
            return;
        };
        let directory = self
            .local_agent_directory(session)
            .or_else(clarp_core::dirs::home)
            .map_or_else(|| "/".to_owned(), |path| path.to_string_lossy().into_owned());
        let title = format!("{} · {}", display_name(&agent), self.session_tier_label(&agent).unwrap_or(agent.backend.clone()));
        let command = clarp_core::links::agent_terminal_command(&bridge, session, &self.base_url);
        let xdg = clarp_core::links::find_executable("xdg-terminal-exec").is_some();
        let (launcher, launch_arguments) = clarp_core::links::terminal_command(xdg, &title, &directory, &command);
        let command = TerminalCommand { program: launcher, arguments: launch_arguments, directory };
        if let Err(error) = (self.launch.terminal)(&command) {
            eprintln!("Engine: could not start {}: {error}", command.program);
            // i18n: error banner: the computer's terminal app could not be started for the agent's terminal
            self.set_error(&if xdg { tr!("Could not start the default terminal") } else { tr!("No default terminal launcher was found") });
        }
    }

    // ---- replies -----------------------------------------------------------------------

    /// Replies for launch and lifecycle tags; true when handled. The
    /// server-info reply is observed and passed on.
    pub(crate) fn lifecycle_json(&mut self, tag: &str, object: &Object) -> bool {
        let array = |key: &str| json::array(object, key);
        if tag == "server-info" {
            self.apply_host_launch_directory_default(&json::string(object, "default_cwd"));
            self.load_model_catalog();
            return false;
        }
        if self.queue_json(tag, object) {
            return true;
        }
        if tag == "model-catalog" {
            self.read_tier_catalog(object);
            self.launch.catalog = object.clone();
            if self.launch.tiers.is_some() {
                self.changes.push(Change::Roster);
            }
            self.launch.catalog_result = Some(true);
            self.changes.push(Change::Launch);
        } else if tag == "contact-create" || tag.starts_with("agent-create:") {
            self.created_agent(tag, object);
        } else if let Some(session) = tag.strip_prefix("agent-release:").or_else(|| tag.strip_prefix("agent-setting:")) {
            let session = session.to_owned();
            self.request_snapshot();
            self.changes.push(Change::AgentMutated(session));
        } else if tag == "schedule-toggle:" {
            self.request_snapshot();
        } else if let Some(generation) = tag.strip_prefix("past-sessions:") {
            if generation.parse::<u64>().ok() == Some(self.launch.past_sessions_generation) {
                self.launch.past_sessions = array("sessions");
                self.launch.past_sessions_loading = false;
                self.changes.push(Change::Launch);
            }
        } else if let Some(generation) = tag.strip_prefix("launch-directories:") {
            if generation.parse::<u64>().ok() == Some(self.launch.launch_directory_generation) {
                self.launch.launch_directories = array("matches");
                self.apply_host_launch_directory_default(&json::string(object, "home"));
                self.launch.launch_directories_loading = false;
                self.changes.push(Change::Launch);
            }
        } else if tag == "directory-suggestions" {
            self.launch.directory_suggestions = array("matches");
            self.changes.push(Change::Launch);
        } else if tag == "favorite-paths" {
            self.launch.favorite_paths = array("paths");
            self.changes.push(Change::Launch);
        } else if let Some(session) = tag.strip_prefix("assignment-options:") {
            if session == self.launch.assignment_session {
                self.launch.assignment_contacts = array("contacts");
                self.changes.push(Change::Launch);
            }
        } else if let Some(session) = tag.strip_prefix("agent-assignment:") {
            let session = session.to_owned();
            self.request_snapshot();
            self.changes.push(Change::AssignmentSucceeded(session));
        } else {
            return false;
        }
        true
    }

    /// True when the failure is handled (or stale) and must not surface;
    /// other launch failures clear their loading state and fall through to
    /// the error.
    pub(crate) fn lifecycle_failure(&mut self, tag: &str, message: &str, status: u16) -> bool {
        if tag == "model-catalog" {
            self.launch.catalog_result = Some(false);
            self.changes.push(Change::Launch);
        }
        if tag == "contact-create" {
            // The Host's own message, without an HTTP suffix: it explains
            // what to change (a forbidden folder, an occupied contact).
            self.launch.starting_backend.clear();
            self.launch.starting_contact.clear();
            if message == "contact_pool_empty" {
                self.changes.push(Change::LaunchPoolEmpty);
            } else {
                self.set_error(message);
            }
            self.changes.push(Change::Launch);
            return true;
        }
        if let Some(generation) = tag.strip_prefix("past-sessions:") {
            if generation.parse::<u64>().ok() != Some(self.launch.past_sessions_generation) {
                return true;
            }
            self.launch.past_sessions_loading = false;
            self.changes.push(Change::Launch);
        } else if let Some(generation) = tag.strip_prefix("launch-directories:") {
            if generation.parse::<u64>().ok() != Some(self.launch.launch_directory_generation) {
                return true;
            }
            self.launch.launch_directories_loading = false;
            self.changes.push(Change::Launch);
        } else if tag == "directory-suggestions" {
            self.launch.directory_suggestions.clear();
            self.changes.push(Change::Launch);
        } else if tag == "favorite-paths" {
            self.launch.favorite_paths.clear();
            self.changes.push(Change::Launch);
        }
        self.queue_failure(tag, message, status)
    }
}
