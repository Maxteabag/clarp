//! Pure refresh planning, hot-path dirty-flag classification, saved-host
//! ordering, and sidebar geometry helpers.
//!
//! Centralizing refresh classification in `clarp-presenter` lets us unit-test
//! that high-frequency streaming ticks (`Change::Live`, `Change::Conversation`)
//! never trigger redundant full-model rebuilds or look-setting writes.

use std::collections::HashMap;

use clarp_core::roster::AgentRow;
use clarp_engine::Change;

use crate::ports::SavedHostsPort;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedHostVm {
    pub url: String,
    pub name: String,
    pub current: bool,
    pub managed: bool,
    pub org_name: String,
}

/// Projects the six most recent saved Hosts, always including the active Host,
/// preserving their original relative ordering.
pub fn project_saved_hosts(port: &(impl SavedHostsPort + ?Sized)) -> Vec<SavedHostVm> {
    const SHOWN: usize = 6;
    let current = port.base_url();
    let hosts = port.saved_hosts();
    let mut shown: Vec<_> = hosts
        .iter()
        .filter(|h| h.url == current)
        .chain(hosts.iter().filter(|h| h.url != current))
        .take(SHOWN)
        .collect();
    shown.sort_by_key(|h| hosts.iter().position(|x| x.url == h.url));
    shown
        .into_iter()
        .map(|host| SavedHostVm {
            url: host.url.clone(),
            name: host.label(),
            current: host.url == current,
            managed: host.is_managed(),
            org_name: host.org_name.clone(),
        })
        .collect()
}

/// Computes the compact explorer's width in O(1) space (zero temporary `Vec`
/// allocation per sidebar refresh).
pub fn compute_compact_width<'a, I>(
    rows: I,
    body_size: f32,
    avatar: f32,
) -> f32
where
    I: IntoIterator<Item = (&'a str, i32)>,
{
    let mut total_chars: usize = 0;
    let mut named_count: usize = 0;
    let mut has_queue = false;
    for (name, queue) in rows {
        let len = name.chars().count();
        if len > 0 {
            total_chars += len;
            named_count += 1;
        }
        if queue > 0 {
            has_queue = true;
        }
    }
    let average = if named_count == 0 {
        8.0
    } else {
        total_chars as f32 / named_count as f32
    };
    let char_width = body_size * 0.6;
    let queue_badge = if has_queue { 22.0 } else { 0.0 };
    // Sidebar and frame padding, row padding, the avatar and its gap.
    let chrome = 16.0 + 12.0 + 20.0 + avatar + 10.0 + 12.0;
    (chrome + queue_badge + average.ceil() * char_width).clamp(120.0, 320.0)
}

/// `Roster, Updates, Conversation` for a perf log line.
pub fn change_names(changes: &[Change]) -> String {
    let names: Vec<String> = changes
        .iter()
        .map(|c| {
            format!("{c:?}")
                .split(['(', ' ', '{'])
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    names.join(", ")
}

/// Exact set of UI subsystems that need updating for a batch of `Change`s.
///
/// Computing this once per `App::refresh` call keeps streaming hot-path ticks
/// (`Change::Live`, `Change::Conversation`) from redundantly rebuilding rooms,
/// archived lists, look-setting globals, or unrelated surface views.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefreshPlan {
    pub preferences: bool,
    pub server_info: bool,
    pub selection: bool,
    pub send_choices: bool,
    pub chats_changed: bool,
    pub rooms_changed: bool,
    pub archived_changed: bool,
    pub portraits_only: bool,
    pub saved_hosts: bool,
    pub connection_chrome: bool,
    pub selected_name: bool,
    pub hints_for_pane: bool,
    pub roster_note: bool,
    pub switcher: bool,
    pub settings_page: bool,
    pub model_pill: bool,
    pub policy_badge: bool,
    pub artifacts_panel: bool,
    pub look_prefs: bool,
    pub updates_surface: bool,
    pub stories_surface: bool,
    pub teams_surface: bool,
    pub intentions_surface: bool,
    pub dashboards_surface: bool,
    pub launch_overlays: bool,
    pub profile_surface: bool,
    pub publications_surface: bool,
    pub artifact_clock: bool,
    pub skills_inspector: bool,
}

impl RefreshPlan {
    /// Classifies `changes` into minimal dirty flags.
    pub fn classify(changes: &[Change], selected: &str, searching_messages: bool) -> Self {
        let mut plan = Self::default();
        let mut non_portrait_list_change = false;
        for c in changes {
            match c {
                Change::Preferences => {
                    plan.preferences = true;
                    plan.send_choices = true;
                    plan.connection_chrome = true;
                    plan.switcher = true;
                    plan.settings_page = true;
                    plan.model_pill = true;
                    plan.policy_badge = true;
                    plan.look_prefs = true;
                    plan.profile_surface = true;
                }
                Change::ServerInfo => {
                    plan.server_info = true;
                    plan.send_choices = true;
                    plan.saved_hosts = true;
                    plan.connection_chrome = true;
                    plan.switcher = true;
                    plan.settings_page = true;
                    plan.model_pill = true;
                    plan.policy_badge = true;
                    plan.skills_inspector = true;
                }
                Change::Selection => {
                    plan.selection = true;
                    plan.send_choices = true;
                    plan.chats_changed = true;
                    plan.rooms_changed = true;
                    plan.archived_changed = true;
                    plan.selected_name = true;
                    plan.connection_chrome = true;
                    plan.hints_for_pane = true;
                    plan.model_pill = true;
                    plan.artifacts_panel = true;
                    plan.launch_overlays = true;
                    plan.artifact_clock = true;
                    plan.skills_inspector = true;
                    non_portrait_list_change = true;
                }
                Change::Roster => {
                    plan.chats_changed = true;
                    plan.rooms_changed = true;
                    plan.selected_name = true;
                    plan.connection_chrome = true;
                    plan.switcher = true;
                    plan.model_pill = true;
                    plan.updates_surface = true;
                    plan.teams_surface = true;
                    plan.intentions_surface = true;
                    plan.launch_overlays = true;
                    plan.profile_surface = true;
                    plan.publications_surface = true;
                    non_portrait_list_change = true;
                }
                Change::Rooms => {
                    plan.rooms_changed = true;
                    plan.selected_name = true;
                    non_portrait_list_change = true;
                }
                Change::Archive => {
                    plan.archived_changed = true;
                    plan.selected_name = true;
                    non_portrait_list_change = true;
                }
                Change::Avatars => {
                    plan.chats_changed = true;
                    plan.rooms_changed = true;
                    plan.archived_changed = true;
                    plan.profile_surface = true;
                }
                Change::Updates => {
                    plan.chats_changed = true;
                    plan.artifacts_panel = true;
                    plan.updates_surface = true;
                    plan.stories_surface = true;
                    plan.profile_surface = true;
                    plan.publications_surface = true;
                    plan.artifact_clock = true;
                    non_portrait_list_change = true;
                }
                Change::Processes | Change::Stopped(_) => {
                    plan.updates_surface = true;
                }
                Change::Teams => {
                    plan.teams_surface = true;
                    plan.profile_surface = true;
                }
                Change::Intentions => {
                    plan.intentions_surface = true;
                }
                Change::Dashboards => {
                    plan.dashboards_surface = true;
                }
                Change::LoadedSkills => {
                    plan.skills_inspector = true;
                    plan.settings_page = true;
                }
                Change::Profile | Change::Voices | Change::Orchestrator => {
                    plan.profile_surface = true;
                }
                Change::Publications | Change::Media => {
                    plan.publications_surface = true;
                }
                Change::Hosts | Change::Endpoint => {
                    plan.saved_hosts = true;
                    plan.connection_chrome = true;
                }
                Change::Connection | Change::HostDown | Change::PeerRepaired(_) | Change::Error => {
                    plan.connection_chrome = true;
                    if matches!(c, Change::Connection) {
                        plan.settings_page = true;
                        plan.policy_badge = true;
                        plan.intentions_surface = true;
                        plan.dashboards_surface = true;
                        plan.launch_overlays = true;
                        plan.profile_surface = true;
                        plan.publications_surface = true;
                    }
                    if matches!(c, Change::Error) {
                        plan.launch_overlays = true;
                    }
                }
                Change::HostStatus | Change::NotificationSettings => {
                    plan.settings_page = true;
                    if matches!(c, Change::NotificationSettings) {
                        plan.profile_surface = true;
                    }
                }
                Change::Panes => {
                    plan.selected_name = true;
                    plan.connection_chrome = true;
                    plan.hints_for_pane = true;
                    plan.artifacts_panel = true;
                    plan.artifact_clock = true;
                }
                Change::Composer(_) => {
                    plan.hints_for_pane = true;
                    plan.launch_overlays = true;
                }
                Change::Live(s) => {
                    if s == selected {
                        plan.hints_for_pane = true;
                    }
                }
                Change::Conversation(s) => {
                    plan.artifact_clock = true;
                    if s == selected {
                        plan.artifacts_panel = true;
                        plan.connection_chrome = true;
                    }
                    if searching_messages {
                        plan.switcher = true;
                    }
                }
                Change::RosterFreshness => {
                    plan.roster_note = true;
                    plan.switcher = true;
                }
                Change::Search => {
                    plan.switcher = true;
                }
                Change::Launch => {
                    plan.model_pill = true;
                    plan.launch_overlays = true;
                    plan.profile_surface = true;
                }
                Change::LaunchPoolEmpty
                | Change::AssignmentSucceeded(_)
                | Change::AssignmentRequested { .. } => {
                    plan.launch_overlays = true;
                }
                Change::AgentMutated(s) => {
                    plan.launch_overlays = true;
                    plan.profile_surface = true;
                    if s == selected {
                        plan.selected_name = true;
                    }
                }
                _ => {}
            }
        }
        plan.portraits_only = !non_portrait_list_change;
        plan
    }

    /// Coalesces `other` into `self` by taking the union of all dirty flags.
    pub fn merge(&mut self, other: Self) {
        let self_list = self.chats_changed || self.rooms_changed || self.archived_changed;
        let other_list = other.chats_changed || other.rooms_changed || other.archived_changed;
        self.preferences |= other.preferences;
        self.server_info |= other.server_info;
        self.selection |= other.selection;
        self.send_choices |= other.send_choices;
        self.chats_changed |= other.chats_changed;
        self.rooms_changed |= other.rooms_changed;
        self.archived_changed |= other.archived_changed;
        self.portraits_only = match (self_list, other_list) {
            (false, false) => self.portraits_only && other.portraits_only,
            (false, true) => other.portraits_only,
            (true, false) => self.portraits_only,
            (true, true) => self.portraits_only && other.portraits_only,
        };
        self.saved_hosts |= other.saved_hosts;
        self.connection_chrome |= other.connection_chrome;
        self.selected_name |= other.selected_name;
        self.hints_for_pane |= other.hints_for_pane;
        self.roster_note |= other.roster_note;
        self.switcher |= other.switcher;
        self.settings_page |= other.settings_page;
        self.model_pill |= other.model_pill;
        self.policy_badge |= other.policy_badge;
        self.artifacts_panel |= other.artifacts_panel;
        self.look_prefs |= other.look_prefs;
        self.updates_surface |= other.updates_surface;
        self.stories_surface |= other.stories_surface;
        self.teams_surface |= other.teams_surface;
        self.intentions_surface |= other.intentions_surface;
        self.dashboards_surface |= other.dashboards_surface;
        self.launch_overlays |= other.launch_overlays;
        self.profile_surface |= other.profile_surface;
        self.publications_surface |= other.publications_surface;
        self.artifact_clock |= other.artifact_clock;
        self.skills_inspector |= other.skills_inspector;
    }

    /// True when `chats_changed` was triggered solely by `Change::Selection`
    /// (no `Roster`, `Updates`, or `Avatars`), so callers can flip the
    /// `selected` bit in place on the 1–2 affected rows instead of rebuilding
    /// the entire sidebar model and re-fetching portraits.
    pub fn selection_only_chats(&self, changes: &[Change]) -> bool {
        self.chats_changed
            && self.selection
            && !changes
                .iter()
                .any(|c| matches!(c, Change::Roster | Change::Updates | Change::Avatars))
    }

    /// True when `Change::Selection` (without `Change::Rooms` or `Change::Roster`
    /// or `Change::Avatars`) actually needs to rebuild the Rooms model: only if
    /// the newly selected session is a room or an existing room row was selected.
    pub fn needs_rooms_rebuild(
        &self,
        changes: &[Change],
        selected: &str,
        any_room_was_selected: bool,
        selected_is_room: bool,
    ) -> bool {
        if !self.rooms_changed {
            return false;
        }
        let non_selection = changes
            .iter()
            .any(|c| matches!(c, Change::Rooms | Change::Roster | Change::Avatars));
        non_selection || any_room_was_selected || selected_is_room || selected.starts_with("pair:")
    }

    /// True when `Change::Selection` (without `Change::Archive` or `Change::Avatars`)
    /// actually needs to rebuild the Archived model: only if the newly selected
    /// session is archived or an existing archived row was selected.
    pub fn needs_archived_rebuild(
        &self,
        changes: &[Change],
        any_archived_was_selected: bool,
        selected_is_archived: bool,
    ) -> bool {
        if !self.archived_changed {
            return false;
        }
        let non_selection = changes
            .iter()
            .any(|c| matches!(c, Change::Archive | Change::Avatars));
        non_selection || any_archived_was_selected || selected_is_archived
    }
}

/// Computes parent-session chains once for a slice of roster rows, avoiding
/// repeated `Vec<String>` allocations during snooze partitioning and helper folding.
pub fn compute_ancestor_chains<'a>(
    rows: &'a [AgentRow],
    by_agent_id: &HashMap<&'a str, &'a AgentRow>,
) -> HashMap<&'a str, Vec<&'a str>> {
    let parent_of = |row: &'a AgentRow| -> Option<&'a AgentRow> {
        if !row.is_helpers_chat() || row.parent_agent_id.is_empty() {
            return None;
        }
        match by_agent_id.get(row.parent_agent_id.as_str()).copied() {
            Some(parent) if parent.session != row.session => Some(parent),
            Some(_) => rows
                .iter()
                .find(|r| r.agent_id == row.parent_agent_id && r.session != row.session),
            None => None,
        }
    };
    let mut chains: HashMap<&'a str, Vec<&'a str>> = HashMap::with_capacity(rows.len());
    for row in rows {
        if !row.is_helpers_chat() || row.parent_agent_id.is_empty() {
            continue;
        }
        let mut chain = Vec::new();
        let mut current = parent_of(row);
        while let Some(parent) = current {
            if chain.contains(&parent.session.as_str()) {
                break;
            }
            chain.push(parent.session.as_str());
            current = parent_of(parent);
        }
        if !chain.is_empty() {
            chains.insert(row.session.as_str(), chain);
        }
    }
    chains
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_streaming_live_tick_short_circuits_all_unrelated_surfaces_and_look_prefs() {
        let plan = RefreshPlan::classify(&[Change::Live("s1".into())], "s1", false);
        assert!(plan.hints_for_pane);
        assert!(!plan.updates_surface);
        assert!(!plan.stories_surface);
        assert!(!plan.teams_surface);
        assert!(!plan.intentions_surface);
        assert!(!plan.dashboards_surface);
        assert!(!plan.launch_overlays);
        assert!(!plan.profile_surface);
        assert!(!plan.publications_surface);
        assert!(!plan.artifact_clock);
        assert!(!plan.chats_changed);
        assert!(!plan.look_prefs);
    }

    #[test]
    fn surface_changes_wake_only_their_owning_subsystems() {
        let dash = RefreshPlan::classify(&[Change::Dashboards], "s1", false);
        assert!(dash.dashboards_surface);
        assert!(!dash.teams_surface && !dash.profile_surface && !dash.updates_surface);

        let prof = RefreshPlan::classify(&[Change::Profile], "s1", false);
        assert!(prof.profile_surface);
        assert!(!prof.dashboards_surface && !prof.publications_surface);

        let pubs = RefreshPlan::classify(&[Change::Publications], "s1", false);
        assert!(pubs.publications_surface);
        assert!(!prof.publications_surface && !pubs.profile_surface);

        let prefs = RefreshPlan::classify(&[Change::Preferences], "s1", false);
        assert!(prefs.profile_surface && prefs.look_prefs && prefs.settings_page);
    }
}
