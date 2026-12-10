use std::sync::LazyLock;

use fancy_regex::Regex;
use serde_json::{Value, json};

use crate::json::Object;
use super::{MAXIMUM_DEPTH, MAXIMUM_PANES, is_artifact_session};

pub(super) fn clamped_ratio(ratio: f64) -> f64 {
    ratio.clamp(0.15, 0.85)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Leaf { id: String, session: String },
    Split { id: String, direction: String, ratio: f64, first: Box<Node>, second: Box<Node> },
}

impl Node {
    pub(super) fn leaf(id: String, session: String) -> Self {
        Self::Leaf { id, session }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Leaf { id, .. } | Self::Split { id, .. } => id,
        }
    }

    pub(super) fn is_leaf(&self) -> bool {
        matches!(self, Self::Leaf { .. })
    }

    pub(super) fn find(&self, target: &str) -> Option<&Node> {
        if target.is_empty() {
            return None;
        }
        if self.id() == target {
            return Some(self);
        }
        match self {
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => first.find(target).or_else(|| second.find(target)),
        }
    }

    pub(super) fn find_mut(&mut self, target: &str) -> Option<&mut Node> {
        if target.is_empty() {
            return None;
        }
        if self.id() == target {
            return Some(self);
        }
        match self {
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => {
                if first.find(target).is_some() { first.find_mut(target) } else { second.find_mut(target) }
            }
        }
    }

    pub(super) fn find_leaf(&self, target: &str) -> Option<&Node> {
        self.find(target).filter(|node| node.is_leaf())
    }

    pub(super) fn leaves(&self) -> Vec<&Node> {
        match self {
            Self::Leaf { .. } => vec![self],
            Self::Split { first, second, .. } => {
                let mut out = first.leaves();
                out.extend(second.leaves());
                out
            }
        }
    }

    pub fn serialize(&self) -> Value {
        match self {
            Self::Leaf { id, session } => json!({"id": id, "kind": "leaf", "session": session}),
            Self::Split { id, direction, ratio, first, second } => json!({
                "id": id, "kind": "split", "direction": direction, "ratio": ratio,
                "first": first.serialize(), "second": second.serialize(),
            }),
        }
    }

    /// Replace the leaf `target` with a split of it and `new_leaf`.
    pub(super) fn split(&mut self, target: &str, direction: &str, new_leaf: Node, split_id: String) -> bool {
        match self {
            Self::Leaf { id, .. } if id == target => {
                let old = std::mem::replace(self, Node::leaf(String::new(), String::new()));
                *self = Self::Split {
                    id: split_id,
                    direction: direction.to_owned(),
                    ratio: 0.5,
                    first: Box::new(old),
                    second: Box::new(new_leaf),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                if first.find(target).is_some() {
                    first.split(target, direction, new_leaf, split_id)
                } else {
                    second.split(target, direction, new_leaf, split_id)
                }
            }
        }
    }

    /// Swap two leaves' positions in the split tree while keeping each leaf's
    /// `id` and `session` intact (moving one pane into the other's slot).
    pub(super) fn swap_leaves(&mut self, first_id: &str, second_id: &str) -> bool {
        if first_id.is_empty() || second_id.is_empty() || first_id == second_id {
            return false;
        }
        let Some(Node::Leaf { session: first_session, .. }) = self.find_leaf(first_id).cloned() else {
            return false;
        };
        let Some(Node::Leaf { session: second_session, .. }) = self.find_leaf(second_id).cloned() else {
            return false;
        };
        fn replace(node: &mut Node, a_id: &str, a_sess: &str, b_id: &str, b_sess: &str) {
            match node {
                Node::Leaf { id, session } => {
                    if id == a_id {
                        *id = b_id.to_owned();
                        *session = b_sess.to_owned();
                    } else if id == b_id {
                        *id = a_id.to_owned();
                        *session = a_sess.to_owned();
                    }
                }
                Node::Split { first, second, .. } => {
                    replace(first, a_id, a_sess, b_id, b_sess);
                    replace(second, a_id, a_sess, b_id, b_sess);
                }
            }
        }
        replace(self, first_id, &first_session, second_id, &second_session);
        true
    }

    /// Flip the nearest split containing `target` between `"vertical"`
    /// (side-by-side) and `"horizontal"` (top/bottom).
    pub(super) fn toggle_nearest_split(&mut self, target: &str) -> bool {
        let Self::Split { direction, first, second, .. } = self else { return false };
        let in_first = first.find(target).is_some();
        if !in_first && second.find(target).is_none() {
            return false;
        }
        let child = if in_first { first } else { second };
        if !child.is_leaf() && child.toggle_nearest_split(target) {
            return true;
        }
        *direction = if direction == "vertical" { "horizontal".into() } else { "vertical".into() };
        true
    }

    /// Re-orient the nearest split containing `target` to `want_direction`
    /// (`"vertical"` or `"horizontal"`) when it currently runs perpendicular,
    /// placing `target`'s branch in `first` (`put_first == true`) or `second`.
    pub(super) fn reorient_parent_split(&mut self, target: &str, want_direction: &str, put_first: bool) -> bool {
        let Self::Split { direction, first, second, .. } = self else { return false };
        let in_first = first.find(target).is_some();
        if !in_first && second.find(target).is_none() {
            return false;
        }
        let handled_below = if in_first {
            !first.is_leaf() && first.reorient_parent_split(target, want_direction, put_first)
        } else {
            !second.is_leaf() && second.reorient_parent_split(target, want_direction, put_first)
        };
        if handled_below {
            return true;
        }
        if direction == want_direction {
            return false;
        }
        *direction = want_direction.to_owned();
        if in_first != put_first {
            std::mem::swap(first, second);
        }
        true
    }

    /// Return a copy of this tree with ephemeral `artifact:` leaves removed so
    /// saved layouts remain clean across restarts and older clients.
    pub(super) fn without_artifact_leaves(&self) -> Node {
        let mut copy = self.clone();
        let artifact_ids: Vec<String> = copy
            .leaves()
            .into_iter()
            .filter_map(|leaf| match leaf {
                Node::Leaf { id, session } if is_artifact_session(session) => Some(id.clone()),
                _ => None,
            })
            .collect();
        for id in artifact_ids {
            if copy.leaves().len() > 1 {
                copy.close(&id);
            } else if let Some(Node::Leaf { session, .. }) = copy.find_mut(&id) {
                session.clear();
            }
        }
        copy
    }

    /// Remove leaf `target`; its sibling takes the parent's place.
    pub(super) fn close(&mut self, target: &str) -> bool {
        let Self::Split { first, second, .. } = self else { return false };
        if first.is_leaf() && first.id() == target {
            *self = std::mem::replace(second.as_mut(), Node::leaf(String::new(), String::new()));
            return true;
        }
        if second.is_leaf() && second.id() == target {
            *self = std::mem::replace(first.as_mut(), Node::leaf(String::new(), String::new()));
            return true;
        }
        first.close(target) || second.close(target)
    }

    pub(super) fn set_ratio(&mut self, split_id: &str, value: f64) -> bool {
        let Self::Split { id, ratio, first, second, .. } = self else { return false };
        if id == split_id {
            let next = clamped_ratio(value);
            if (*ratio - next).abs() <= 1e-12 * ratio.abs().max(next.abs()) {
                return false;
            }
            *ratio = next;
            return true;
        }
        first.set_ratio(split_id, value) || second.set_ratio(split_id, value)
    }

    pub(super) fn resize_nearest(&mut self, target: &str, delta: f64) -> bool {
        let Self::Split { ratio, first, second, .. } = self else { return false };
        let in_first = first.find(target).is_some();
        if !in_first && second.find(target).is_none() {
            return false;
        }
        let child = if in_first { first } else { second };
        if !child.is_leaf() && child.resize_nearest(target, delta) {
            return true;
        }
        *ratio = clamped_ratio(*ratio + delta);
        true
    }

    pub(super) fn equalize(&mut self) {
        if let Self::Split { ratio, first, second, .. } = self {
            *ratio = 0.5;
            first.equalize();
            second.equalize();
        }
    }

    pub(super) fn layout(&self, x: f64, y: f64, width: f64, height: f64, panes: &mut Vec<Object>, splits: &mut Vec<Object>) {
        match self {
            Self::Leaf { .. } => {
                let mut pane = self.serialize().as_object().cloned().unwrap_or_default();
                pane.insert("x".into(), json!(x));
                pane.insert("y".into(), json!(y));
                pane.insert("width".into(), json!(width));
                pane.insert("height".into(), json!(height));
                panes.push(pane);
            }
            Self::Split { id, direction, ratio, first, second } => {
                splits.push(
                    json!({"id": id, "direction": direction, "ratio": ratio, "x": x, "y": y, "width": width, "height": height})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                if direction == "vertical" {
                    let first_width = width * ratio;
                    first.layout(x, y, first_width, height, panes, splits);
                    second.layout(x + first_width, y, width - first_width, height, panes, splits);
                } else {
                    let first_height = height * ratio;
                    first.layout(x, y, width, first_height, panes, splits);
                    second.layout(x, y + first_height, width, height - first_height, panes, splits);
                }
            }
        }
    }

    pub(super) fn panes(&self) -> Vec<Object> {
        let (mut panes, mut splits) = (Vec::new(), Vec::new());
        self.layout(0.0, 0.0, 1.0, 1.0, &mut panes, &mut splits);
        panes
    }
}

/// QVariant::toDouble for a JSON value: numbers and numeric strings.
pub(super) fn variant_double(value: Option<&Value>, fallback: f64) -> f64 {
    match value {
        None => fallback,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(_) => 0.0,
    }
}

pub(super) fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// Rebuild a tree from saved JSON, rejecting anything malformed, deeper than
/// 8 levels or with more than 16 panes. Tracks the highest numeric id.
pub fn deserialize(value: &Value, depth: usize, leaf_count: &mut usize, highest: &mut u64) -> Option<Node> {
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:pane|split)-(\d+)$").expect("pattern"));
    if depth > MAXIMUM_DEPTH {
        return None;
    }
    let id = text(value.get("id"));
    let kind = text(value.get("kind"));
    let number = ID.captures(&id).ok().flatten()?.get(1)?.as_str().parse::<u64>().unwrap_or(0);
    if kind != "leaf" && kind != "split" {
        return None;
    }
    *highest = (*highest).max(number);
    if kind == "leaf" {
        *leaf_count += 1;
        if *leaf_count > MAXIMUM_PANES {
            return None;
        }
        return Some(Node::leaf(id, text(value.get("session"))));
    }
    let direction = if text(value.get("direction")) == "horizontal" { "horizontal" } else { "vertical" };
    let ratio = clamped_ratio(variant_double(value.get("ratio"), 0.5));
    let first = deserialize(value.get("first").unwrap_or(&Value::Null), depth + 1, leaf_count, highest)?;
    let second = deserialize(value.get("second").unwrap_or(&Value::Null), depth + 1, leaf_count, highest)?;
    Some(Node::Split { id, direction: direction.into(), ratio, first: Box::new(first), second: Box::new(second) })
}

