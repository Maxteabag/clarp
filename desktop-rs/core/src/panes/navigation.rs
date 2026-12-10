use serde_json::Value;

use crate::json::Object;
use super::{ARTIFACT_PANE_SESSION, MAXIMUM_PANES, Node, PaneTree, is_artifact_session, text};

impl PaneTree {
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
