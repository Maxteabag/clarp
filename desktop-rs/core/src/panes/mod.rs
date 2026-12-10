//! The pane workspace: a binary split tree per workspace, focus, zoom,
//! spatial navigation and conflict-safe persistence. Port of
//! the C++ client's `PaneTreeModel`.

use std::collections::{BTreeMap, HashSet};
use serde_json::{Map, Value, json};

use crate::json::Object;
use crate::tr;

// i18n-screen: window

const MAXIMUM_DEPTH: usize = 8;
const MAXIMUM_PANES: usize = 16;
const MAXIMUM_WORKSPACES: usize = 8;

/// Session prefix marking a first-class Artifact / Living Canvas pane inside
/// the workspace split tree. Artifact panes participate in spatial focus,
/// movement/swapping, split drag-resizing, zooming, and closing just like chat
/// panes, while keeping the workspace's active chat selection untouched.
pub const ARTIFACT_PANE_PREFIX: &str = "artifact:";
pub const ARTIFACT_PANE_SESSION: &str = "artifact:panel";

pub fn is_artifact_session(session: &str) -> bool {
    session.starts_with(ARTIFACT_PANE_PREFIX)
}


mod node;
mod store;

pub use node::{Node, deserialize};
use node::text;
pub use store::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    TreeChanged,
    ActivePaneChanged,
    WorkspaceSaveWarningChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRequest {
    pub encoded: String,
    pub expected_collection: String,
    pub recovery_id: String,
    pub force: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteResult {
    pub encoded: String,
    pub saved_collection: bool,
    pub conflict: bool,
    pub settings_error: bool,
    /// On a conflict: the newer collection another window saved.
    pub latest: String,
}


#[derive(Debug)]
pub struct PaneTree {
    root: Node,
    active_pane_id: String,
    zoomed_pane_id: String,
    next_id: u64,
    active_workspace: String,
    workspace_states: BTreeMap<String, Object>,
    workspace_names: BTreeMap<String, String>,
    persistence: bool,
    last_collection: String,
    recovery_id: String,
    save_warning: String,
    /// The newer collection a conflict found, accepted when dismissed.
    conflict_latest: String,
    pending_write: Option<WriteRequest>,
    write_in_flight: bool,
    signals: Vec<Signal>,
}

impl Default for PaneTree {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneTree {
    /// A single empty pane, not persisted.
    pub fn new() -> Self {
        Self {
            root: Node::leaf("pane-1".into(), String::new()),
            active_pane_id: "pane-1".into(),
            zoomed_pane_id: String::new(),
            next_id: 1,
            active_workspace: "workspace-1".into(),
            workspace_states: BTreeMap::new(),
            workspace_names: BTreeMap::from([("workspace-1".into(), "Main".into())]),
            persistence: false,
            last_collection: String::new(),
            recovery_id: uuid::Uuid::new_v4().to_string(),
            save_warning: String::new(),
            conflict_latest: String::new(),
            pending_write: None,
            write_in_flight: false,
            signals: Vec::new(),
        }
    }

    /// Persisted to `store`. `restore` is false for an empty startup.
    pub fn persisted(store: &dyn WorkspaceStore, restore: bool) -> Self {
        let mut tree = Self::new();
        tree.persistence = true;
        tree.last_collection = store.read_collection();
        if restore {
            tree.restore_collection();
        }
        tree
    }

    fn restore_collection(&mut self) {
        let Ok(Value::Object(document)) = serde_json::from_str::<Value>(&self.last_collection) else { return };
        let states = document.get("states").and_then(Value::as_object).cloned().unwrap_or_default();
        let names = document.get("names").and_then(Value::as_object).cloned().unwrap_or_default();
        let active = text(document.get("active"));
        let version = document.get("version").and_then(Value::as_i64).unwrap_or(0);
        if version != 1 || states.is_empty() || states.len() > MAXIMUM_WORKSPACES || !states.contains_key(&active) {
            return;
        }
        let mut all_ids = HashSet::new();
        let mut highest_seen = self.next_id;
        for (key, state) in &states {
            let (mut count, mut highest) = (0, 0);
            let Some(tree) = deserialize(state.get("root").unwrap_or(&Value::Null), 0, &mut count, &mut highest) else {
                return;
            };
            if !names.contains_key(key) {
                return;
            }
            for leaf in tree.leaves() {
                if !all_ids.insert(leaf.id().to_owned()) {
                    return;
                }
            }
            if tree.find_leaf(&text(state.get("activePaneId"))).is_none() {
                return;
            }
            highest_seen = highest_seen.max(highest);
        }
        self.next_id = highest_seen;
        self.workspace_states =
            states.iter().map(|(k, v)| (k.clone(), v.as_object().cloned().unwrap_or_default())).collect();
        self.workspace_names = names.iter().map(|(k, v)| (k.clone(), text(Some(v)))).collect();
        self.active_workspace = active.clone();
        let state = self.workspace_states[&active].clone();
        self.load_state(&state);
    }

    // ---- read side -------------------------------------------------------

    pub fn take_signals(&mut self) -> Vec<Signal> {
        std::mem::take(&mut self.signals)
    }
    pub fn root_node(&self) -> Value {
        self.root.serialize()
    }
    pub fn display_root(&self) -> Value {
        match self.root.find(&self.zoomed_pane_id) {
            Some(zoomed) => zoomed.serialize(),
            None => self.root_node(),
        }
    }
    pub fn pane_layout(&self) -> Vec<Object> {
        self.root.find(&self.zoomed_pane_id).unwrap_or(&self.root).panes()
    }
    /// Sessions of the currently visible panes in the active workspace
    /// (zoomed pane only when zoomed), without serializing JSON layout maps.
    pub fn visible_sessions(&self) -> Vec<&str> {
        fn collect<'a>(node: &'a Node, out: &mut Vec<&'a str>) {
            match node {
                Node::Leaf { session, .. } => out.push(session.as_str()),
                Node::Split { first, second, .. } => {
                    collect(first, out);
                    collect(second, out);
                }
            }
        }
        let mut out = Vec::new();
        collect(self.root.find(&self.zoomed_pane_id).unwrap_or(&self.root), &mut out);
        out
    }
    pub fn split_layout(&self) -> Vec<Object> {
        let (mut panes, mut splits) = (Vec::new(), Vec::new());
        if self.zoomed_pane_id.is_empty() {
            self.root.layout(0.0, 0.0, 1.0, 1.0, &mut panes, &mut splits);
        }
        splits
    }
    pub fn active_pane_id(&self) -> &str {
        &self.active_pane_id
    }
    pub fn active_session(&self) -> String {
        match self.root.find(&self.active_pane_id) {
            Some(Node::Leaf { session, .. }) => session.clone(),
            _ => String::new(),
        }
    }
    pub fn zoomed_pane_id(&self) -> &str {
        &self.zoomed_pane_id
    }
    pub fn pane_count(&self) -> usize {
        self.root.leaves().len()
    }
    pub fn active_workspace(&self) -> &str {
        &self.active_workspace
    }
    pub fn workspace_save_warning(&self) -> &str {
        &self.save_warning
    }
    pub fn workspaces(&self) -> Vec<Object> {
        self.workspace_names
            .iter()
            .map(|(id, name)| json!({"id": id, "name": name}).as_object().cloned().unwrap_or_default())
            .collect()
    }

    /// Every pane of every workspace, so views can keep hidden workspaces'
    /// panes alive; only the active workspace's panes are `shown`.
    pub fn view_layout(&self) -> Vec<Object> {
        let mut out = Vec::new();
        for mut row in self.root.panes() {
            let id = text(row.get("id"));
            row.insert("shown".into(), json!(self.zoomed_pane_id.is_empty() || self.zoomed_pane_id == id));
            if self.zoomed_pane_id == id {
                for (key, value) in [("x", 0), ("y", 0), ("width", 1), ("height", 1)] {
                    row.insert(key.into(), json!(value));
                }
            }
            out.push(row);
        }
        for (key, state) in &self.workspace_states {
            if *key == self.active_workspace {
                continue;
            }
            let (mut count, mut highest) = (0, 0);
            if let Some(tree) = deserialize(state.get("root").unwrap_or(&Value::Null), 0, &mut count, &mut highest) {
                for mut row in tree.panes() {
                    row.insert("shown".into(), json!(false));
                    out.push(row);
                }
            }
        }
        out
    }

    pub fn save_state(&self) -> Object {
        json!({"root": self.root_node(), "activePaneId": self.active_pane_id, "zoomedPaneId": self.zoomed_pane_id})
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    // ---- signals and persistence ------------------------------------------

    fn emit_tree(&mut self) {
        self.signals.push(Signal::TreeChanged);
        self.persist_workspaces(false);
    }

    fn emit_active(&mut self) {
        self.signals.push(Signal::ActivePaneChanged);
        self.persist_workspaces(false);
    }

    fn save_state_persisted(&self) -> Object {
        let clean = self.root.without_artifact_leaves();
        let active = if clean.find_leaf(&self.active_pane_id).is_some() {
            self.active_pane_id.clone()
        } else {
            clean.leaves().first().map(|l| l.id().to_owned()).unwrap_or_default()
        };
        let zoom = if !self.zoomed_pane_id.is_empty() && clean.find_leaf(&self.zoomed_pane_id).is_some() {
            self.zoomed_pane_id.clone()
        } else {
            String::new()
        };
        json!({"root": clean.serialize(), "activePaneId": active, "zoomedPaneId": zoom})
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    fn encoded_collection(&self) -> String {
        let mut states: Map<String, Value> =
            self.workspace_states.iter().map(|(k, v)| (k.clone(), Value::Object(v.clone()))).collect();
        states.insert(self.active_workspace.clone(), Value::Object(self.save_state_persisted()));
        let names: Map<String, Value> =
            self.workspace_names.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str()))).collect();
        json!({"version": 1, "active": self.active_workspace, "names": names, "states": states}).to_string()
    }

    fn persist_workspaces(&mut self, force: bool) {
        if !self.persistence {
            return;
        }
        self.pending_write = Some(WriteRequest {
            encoded: self.encoded_collection(),
            expected_collection: self.last_collection.clone(),
            recovery_id: self.recovery_id.clone(),
            force,
        });
    }

    /// Dismiss the conflict warning, accepting the newer layout another
    /// window saved as this window's base: nothing is overwritten now, and
    /// this window's next change saves normally instead of conflicting
    /// again. Its own layout stays in recovery.
    pub fn dismiss_workspace_save_warning(&mut self) {
        if self.save_warning.is_empty() {
            return;
        }
        if !self.conflict_latest.is_empty() {
            self.last_collection = std::mem::take(&mut self.conflict_latest);
            let base = self.last_collection.clone();
            if let Some(pending) = self.pending_write.as_mut().filter(|p| !p.force) {
                pending.expected_collection = base;
            }
        }
        self.save_warning.clear();
        self.signals.push(Signal::WorkspaceSaveWarningChanged);
    }

    /// Keep this window's layout even though another window saved newer.
    pub fn save_workspace_layout_instead(&mut self) {
        self.persist_workspaces(true);
    }

    /// The next write to run, one at a time; newer layouts replace a queued
    /// one while a write is in flight.
    pub fn next_write(&mut self) -> Option<WriteRequest> {
        if self.write_in_flight {
            return None;
        }
        let request = self.pending_write.take()?;
        self.write_in_flight = true;
        Some(request)
    }

    pub fn finish_write(&mut self, result: &WriteResult) {
        self.write_in_flight = false;
        if result.saved_collection {
            self.last_collection = result.encoded.clone();
            if let Some(pending) = self.pending_write.as_mut().filter(|p| !p.force) {
                pending.expected_collection = result.encoded.clone();
            }
        }
        if result.conflict {
            self.conflict_latest = result.latest.clone();
        }
        let warning = if result.settings_error {
            // i18n: window banner: the pane layout could not be written to disk
            tr!("Workspace layout could not be saved. Check available storage.")
        } else if result.conflict {
            // i18n: window banner: another Clarp window saved its pane layout later; this window's is kept as a recovery copy
            tr!("Another window saved a newer layout. This window's layout is kept in recovery.")
        } else {
            String::new()
        };
        if warning != self.save_warning {
            self.save_warning = warning;
            self.signals.push(Signal::WorkspaceSaveWarningChanged);
        }
    }

    /// Run every queued write synchronously (no event loop, or shutdown).
    pub fn flush_writes(&mut self, store: &dyn WorkspaceStore) {
        while let Some(request) = self.next_write() {
            let result = store.write(&request);
            self.finish_write(&result);
        }
    }

    pub fn has_pending_write(&self) -> bool {
        self.pending_write.is_some()
    }

    // ---- mutations -------------------------------------------------------

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }

    pub fn load_state(&mut self, state: &Object) -> bool {
        let (mut count, mut highest) = (0, 0);
        let Some(tree) = deserialize(state.get("root").unwrap_or(&Value::Null), 0, &mut count, &mut highest) else {
            return false;
        };
        if count == 0 {
            return false;
        }
        let mut ids = HashSet::new();
        fn unique(node: &Node, ids: &mut HashSet<String>) -> bool {
            if !ids.insert(node.id().to_owned()) {
                return false;
            }
            match node {
                Node::Leaf { .. } => true,
                Node::Split { first, second, .. } => unique(first, ids) && unique(second, ids),
            }
        }
        if !unique(&tree, &mut ids) {
            return false;
        }
        let active = text(state.get("activePaneId"));
        if tree.find_leaf(&active).is_none() {
            return false;
        }
        let zoom = text(state.get("zoomedPaneId"));
        if !zoom.is_empty() && tree.find_leaf(&zoom).is_none() {
            return false;
        }
        self.root = tree;
        self.active_pane_id = active;
        self.zoomed_pane_id = zoom;
        self.next_id = self.next_id.max(highest);
        self.emit_tree();
        self.emit_active();
        true
    }

    pub fn create_workspace(&mut self, requested_name: &str) {
        if self.workspace_names.len() >= MAXIMUM_WORKSPACES {
            return;
        }
        self.workspace_states.insert(self.active_workspace.clone(), self.save_state());
        let id = format!("workspace-{}", uuid::Uuid::new_v4());
        let pane = self.next_id("pane");
        self.root = Node::leaf(pane.clone(), String::new());
        self.active_pane_id = pane;
        self.zoomed_pane_id.clear();
        self.active_workspace = id.clone();
        let name = requested_name.trim();
        self.workspace_names.insert(id, if name.is_empty() { "Workspace".into() } else { name.chars().take(60).collect() });
        self.emit_tree();
        self.emit_active();
    }

    pub fn switch_workspace(&mut self, id: &str) {
        if id == self.active_workspace || !self.workspace_states.contains_key(id) {
            return;
        }
        self.workspace_states.insert(self.active_workspace.clone(), self.save_state());
        let state = self.workspace_states[id].clone();
        self.active_workspace = id.to_owned();
        self.load_state(&state);
    }

    /// Closes workspace `id`; the active one gives way to its neighbour in
    /// the tab bar. The last workspace stays.
    pub fn close_workspace(&mut self, id: &str) {
        if self.workspace_names.len() <= 1 || !self.workspace_names.contains_key(id) {
            return;
        }
        let ids: Vec<String> = self.workspace_names.keys().cloned().collect();
        self.workspace_names.remove(id);
        self.workspace_states.remove(id);
        if id != self.active_workspace {
            self.emit_tree();
            return;
        }
        let at = ids.iter().position(|w| w == id).unwrap_or(0);
        let next = ids.get(at + 1).or_else(|| at.checked_sub(1).and_then(|i| ids.get(i))).cloned().unwrap_or_default();
        self.active_workspace = next.clone();
        let state = self.workspace_states.get(&next).cloned().unwrap_or_default();
        if !self.load_state(&state) {
            // A neighbour without a saved layout (never left) starts empty.
            let pane = self.next_id("pane");
            self.root = Node::leaf(pane.clone(), String::new());
            self.active_pane_id = pane;
            self.zoomed_pane_id.clear();
            self.emit_tree();
            self.emit_active();
        }
    }

    pub fn move_active_to_workspace(&mut self, id: &str) {
        if id == self.active_workspace || !self.workspace_states.contains_key(id) {
            return;
        }
        let Some(Node::Leaf { id: pane, session }) = self.root.find(&self.active_pane_id).cloned() else { return };
        if session.is_empty() {
            return;
        }
        let target_state = self.workspace_states[id].clone();
        let (mut count, mut highest) = (0, 0);
        let Some(mut target) = deserialize(target_state.get("root").unwrap_or(&Value::Null), 0, &mut count, &mut highest)
        else {
            return;
        };
        if count >= MAXIMUM_PANES {
            return;
        }
        let target_active = text(target_state.get("activePaneId"));
        let split_id = self.next_id("split");
        if !target.split(&target_active, "vertical", Node::leaf(pane.clone(), session), split_id) {
            return;
        }
        if self.pane_count() == 1 {
            let fresh = self.next_id("pane");
            self.root = Node::leaf(fresh.clone(), String::new());
            self.active_pane_id = fresh;
        } else {
            self.root.close(&pane);
            self.active_pane_id = self.root.leaves()[0].id().to_owned();
        }
        self.zoomed_pane_id.clear();
        self.workspace_states.insert(self.active_workspace.clone(), self.save_state());
        self.root = target;
        self.active_pane_id = pane;
        self.active_workspace = id.to_owned();
        self.emit_tree();
        self.emit_active();
    }

    /// A paired Host changed its server ID. Rewrite chat references in place,
    /// including hidden workspaces, retaining pane IDs, focus and zoom.
    pub fn remap_peer_sessions(&mut self, old: &str, new: &str) {
        fn rewrite(node: &mut Node, old: &str, new: &str) -> bool {
            match node {
                Node::Leaf { session, .. } => {
                    let Some((id, local)) = crate::all_hosts::split(session) else { return false };
                    if id != old { return false; }
                    *session = crate::all_hosts::qualify(new, local);
                    true
                }
                Node::Split { first, second, .. } => {
                    let left = rewrite(first, old, new);
                    let right = rewrite(second, old, new);
                    left || right
                }
            }
        }

        let active = self.active_session();
        let mut changed = rewrite(&mut self.root, old, new);
        for (id, state) in &mut self.workspace_states {
            if *id == self.active_workspace { continue; }
            let Some(root) = state.get_mut("root") else { continue };
            let (mut count, mut highest) = (0, 0);
            if let Some(mut tree) = deserialize(root, 0, &mut count, &mut highest)
                && rewrite(&mut tree, old, new)
            {
                *root = tree.serialize();
                changed = true;
            }
        }
        if changed {
            self.emit_tree();
            if self.active_session() != active {
                self.emit_active();
            }
        }
    }

    pub fn set_active_session(&mut self, new_session: &str) {
        let active = self.active_pane_id.clone();
        match self.root.find_mut(&active) {
            Some(Node::Leaf { session, .. }) if session != new_session => *session = new_session.to_owned(),
            _ => return,
        }
        self.emit_tree();
        self.emit_active();
    }

    pub fn set_pane_session(&mut self, pane_id: &str, new_session: &str) {
        match self.root.find_mut(pane_id) {
            Some(Node::Leaf { session, .. }) if session != new_session => *session = new_session.to_owned(),
            _ => return,
        }
        self.active_pane_id = pane_id.to_owned();
        self.zoomed_pane_id.clear();
        self.emit_tree();
        self.emit_active();
    }

    pub fn split_active(&mut self, direction: &str, session: &str) {
        let Some(Node::Leaf { session: active_session, .. }) = self.root.find(&self.active_pane_id).cloned() else { return };
        let pane = self.next_id("pane");
        let session = if session.is_empty() { active_session } else { session.to_owned() };
        let direction = if direction == "horizontal" { "horizontal" } else { "vertical" };
        let split_id = self.next_id("split");
        let active = self.active_pane_id.clone();
        if self.root.split(&active, direction, Node::leaf(pane.clone(), session), split_id) {
            self.active_pane_id = pane;
            self.zoomed_pane_id.clear();
            self.emit_tree();
            self.emit_active();
        }
    }

    pub fn close_pane(&mut self, pane_id: &str) {
        if self.pane_count() <= 1 || self.root.find(pane_id).is_none() {
            return;
        }
        let active_closed = self.active_pane_id == pane_id;
        if !self.root.close(pane_id) {
            return;
        }
        if active_closed {
            self.active_pane_id = self.root.leaves().first().map(|l| l.id().to_owned()).unwrap_or_default();
        }
        if self.zoomed_pane_id == pane_id {
            self.zoomed_pane_id.clear();
        }
        self.emit_tree();
        self.emit_active();
    }

    pub fn focus_pane(&mut self, pane_id: &str) {
        if self.root.find_leaf(pane_id).is_none() {
            return;
        }
        let active_changed = self.active_pane_id != pane_id;
        let zoom_changed = !self.zoomed_pane_id.is_empty() && self.zoomed_pane_id != pane_id;
        if !active_changed && !zoom_changed {
            return;
        }
        self.active_pane_id = pane_id.to_owned();
        if zoom_changed {
            self.zoomed_pane_id = pane_id.to_owned();
            self.emit_tree();
        }
        if active_changed {
            self.emit_active();
        }
    }

    fn move_focus(&mut self, target: String) {
        self.active_pane_id = target.clone();
        if !self.zoomed_pane_id.is_empty() {
            self.zoomed_pane_id = target;
            self.emit_tree();
        }
        self.emit_active();
    }

    /// Returns the ID of the first artifact pane in the active workspace, if any.
    pub fn find_artifact_pane(&self) -> Option<String> {
        self.root.leaves().into_iter().find_map(|leaf| match leaf {
            Node::Leaf { id, session } if is_artifact_session(session) => Some(id.clone()),
            _ => None,
        })
    }

    /// True when the active pane is an artifact pane.
    pub fn active_is_artifact(&self) -> bool {
        is_artifact_session(&self.active_session())
    }

    /// Opens (or focuses an existing) Artifact pane directly to the right of
    /// `beside_pane_id` (falling back to the active non-artifact pane).
    pub fn open_artifact_pane(&mut self, beside_pane_id: &str) -> String {
        if let Some(existing) = self.find_artifact_pane() {
            let zoom_changed = !self.zoomed_pane_id.is_empty() && self.zoomed_pane_id != existing;
            if zoom_changed {
                self.zoomed_pane_id.clear();
            }
            let active_changed = self.active_pane_id != existing;
            self.active_pane_id = existing.clone();
            if zoom_changed {
                self.emit_tree();
            }
            if active_changed {
                self.emit_active();
            }
            return existing;
        }
        if self.pane_count() >= MAXIMUM_PANES {
            return self.active_pane_id.clone();
        }
        let anchor = if !beside_pane_id.is_empty()
            && self.root.find_leaf(beside_pane_id).is_some_and(|n| match n {
                Node::Leaf { session, .. } => !is_artifact_session(session),
                _ => false,
            })
        {
            beside_pane_id.to_owned()
        } else if !self.active_is_artifact() && self.root.find_leaf(&self.active_pane_id).is_some() {
            self.active_pane_id.clone()
        } else {
            self.root
                .leaves()
                .first()
                .map(|l| l.id().to_owned())
                .unwrap_or_else(|| self.active_pane_id.clone())
        };
        let pane = self.next_id("pane");
        let split_id = self.next_id("split");
        if self.root.split(&anchor, "vertical", Node::leaf(pane.clone(), ARTIFACT_PANE_SESSION.to_owned()), split_id) {
            self.active_pane_id = pane.clone();
            self.zoomed_pane_id.clear();
            self.emit_tree();
            self.emit_active();
            return pane;
        }
        self.active_pane_id.clone()
    }

    /// Closes all artifact panes in the active workspace, returning true if
    /// any were closed.
    pub fn close_artifact_panes(&mut self) -> bool {
        let ids: Vec<String> = self
            .root
            .leaves()
            .into_iter()
            .filter_map(|leaf| match leaf {
                Node::Leaf { id, session } if is_artifact_session(session) => Some(id.clone()),
                _ => None,
            })
            .collect();
        if ids.is_empty() {
            return false;
        }
        for id in ids {
            if self.pane_count() > 1 {
                self.close_pane(&id);
            } else if let Some(Node::Leaf { session, .. }) = self.root.find_mut(&id) {
                session.clear();
                self.emit_tree();
                self.emit_active();
            }
        }
        true
    }

    /// Spatial neighbor of `pane_id` in `direction` (`left`, `right`, `up`, `down`).
    fn neighbor_in_direction(&self, pane_id: &str, direction: &str) -> Option<String> {
        let panes = self.root.panes();
        if panes.len() <= 1 {
            return None;
        }
        let horizontal = direction == "left" || direction == "right";
        let vertical = direction == "up" || direction == "down";
        if !horizontal && !vertical {
            return None;
        }
        let number = |pane: &Object, key: &str| pane.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        let index = panes.iter().position(|p| text(p.get("id")) == pane_id)?;
        let negative = direction == "left" || direction == "up";
        let current = &panes[index];
        let (cx, cy, cw, ch) = (number(current, "x"), number(current, "y"), number(current, "width"), number(current, "height"));
        let (ccx, ccy) = (cx + cw / 2.0, cy + ch / 2.0);
        let gap = |first_start: f64, first_end: f64, second_start: f64, second_end: f64| {
            if first_end < second_start {
                second_start - first_end
            } else if second_end < first_start {
                first_start - second_end
            } else {
                0.0
            }
        };
        let mut best: Option<([f64; 5], String)> = None;
        for candidate in &panes {
            let candidate_id = text(candidate.get("id"));
            if candidate_id == pane_id {
                continue;
            }
            let (x, y, w, h) = (number(candidate, "x"), number(candidate, "y"), number(candidate, "width"), number(candidate, "height"));
            let (center_x, center_y) = (x + w / 2.0, y + h / 2.0);
            let primary_delta = if horizontal { center_x - ccx } else { center_y - ccy };
            if (negative && primary_delta >= -1e-9) || (!negative && primary_delta <= 1e-9) {
                continue;
            }
            let extends_past_edge = match direction {
                "left" => x < cx - 1e-9,
                "right" => x + w > cx + cw + 1e-9,
                "up" => y < cy - 1e-9,
                _ => y + h > cy + ch + 1e-9,
            };
            if !extends_past_edge {
                continue;
            }
            let orthogonal_gap = if horizontal { gap(cy, cy + ch, y, y + h) } else { gap(cx, cx + cw, x, x + w) };
            let primary_gap = match (horizontal, negative) {
                (true, true) => (cx - (x + w)).max(0.0),
                (true, false) => (x - (cx + cw)).max(0.0),
                (false, true) => (cy - (y + h)).max(0.0),
                (false, false) => (y - (cy + ch)).max(0.0),
            };
            let orthogonal_center = if horizontal { (center_y - ccy).abs() } else { (center_x - ccx).abs() };
            let score = [
                if orthogonal_gap > 1e-9 { 1.0 } else { 0.0 },
                primary_gap,
                orthogonal_gap,
                orthogonal_center,
                primary_delta.abs(),
            ];
            let better = best.as_ref().is_none_or(|(best_score, _)| {
                score.partial_cmp(best_score) == Some(std::cmp::Ordering::Less)
            });
            if better {
                best = Some((score, candidate_id));
            }
        }
        best.map(|(_, target)| target)
    }

    /// Moves the active pane into its spatial neighbor's slot in `direction`
    /// (`left`, `right`, `up`, `down`), keeping focus on the moved pane.
    /// When there is no neighbor in that direction and the pane's parent split
    /// runs perpendicular (e.g. stacked horizontally when moving left/right,
    /// or split vertically when moving up/down), flips that split's axis and
    /// places the active pane on the requested side.
    pub fn move_active(&mut self, direction: &str) -> bool {
        let active = self.active_pane_id.clone();
        if let Some(target) = self.neighbor_in_direction(&active, direction) {
            if !self.root.swap_leaves(&active, &target) {
                return false;
            }
            self.zoomed_pane_id.clear();
            self.emit_tree();
            return true;
        }
        let (want_axis, put_first) = match direction {
            "left" => ("vertical", true),
            "right" => ("vertical", false),
            "up" => ("horizontal", true),
            "down" => ("horizontal", false),
            _ => return false,
        };
        if self.root.reorient_parent_split(&active, want_axis, put_first) {
            self.zoomed_pane_id.clear();
            self.emit_tree();
            return true;
        }
        false
    }

    /// Flips the nearest split containing the active pane between horizontal
    /// (top/bottom) and vertical (side-by-side).
    pub fn toggle_split(&mut self) -> bool {
        let active = self.active_pane_id.clone();
        if self.root.toggle_nearest_split(&active) {
            self.zoomed_pane_id.clear();
            self.emit_tree();
            true
        } else {
            false
        }
    }

    /// prev/next cycle in layout order; left/right/up/down follow the
    /// rendered rectangles and stop at an outer edge instead of wrapping.
    pub fn navigate(&mut self, direction: &str) {
        let panes = self.root.panes();
        if panes.len() <= 1 {
            return;
        }
        if direction == "prev" || direction == "next" {
            let Some(index) = panes.iter().position(|p| text(p.get("id")) == self.active_pane_id) else { return };
            let len = panes.len();
            let next = if direction == "prev" { (index + len - 1) % len } else { (index + 1) % len };
            self.move_focus(text(panes[next].get("id")));
            return;
        }
        if let Some(target) = self.neighbor_in_direction(&self.active_pane_id, direction) {
            self.move_focus(target);
        }
    }

    pub fn toggle_zoom(&mut self) {
        self.zoomed_pane_id =
            if self.zoomed_pane_id == self.active_pane_id { String::new() } else { self.active_pane_id.clone() };
        self.emit_tree();
    }

    pub fn resize_active(&mut self, delta: f64) {
        let active = self.active_pane_id.clone();
        if self.root.resize_nearest(&active, delta) {
            self.emit_tree();
        }
    }

    pub fn set_split_ratio(&mut self, split_id: &str, ratio: f64) {
        if self.root.set_ratio(split_id, ratio) {
            self.emit_tree();
        }
    }

    pub fn equalize(&mut self) {
        self.root.equalize();
        self.emit_tree();
    }
}

