use std::collections::HashMap;

use serde_json::{Value, json};

use super::{
    FETCH_LIVE, Fields, append_output, idle, merge_patch, text_of, truthy, whole_of,
};

/// One conversation's live state, built from snapshots and events: the reference reducer.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub(super) epoch: Value,
    pub(super) lseq: Option<i64>,
    pub(super) activity: Value,
    pub(super) turn: Option<Fields>,
    /// By id, in the order they were first seen.
    pub(super) items: Fields,
    pub(super) awaiting_snapshot: bool,
}

impl Default for View {
    fn default() -> Self {
        Self {
            epoch: Value::Null,
            lseq: None,
            activity: idle(),
            turn: None,
            items: Fields::new(),
            awaiting_snapshot: false,
        }
    }
}

impl View {
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of the last event applied. `None` before the first snapshot.
    pub fn lseq(&self) -> Option<i64> {
        self.lseq
    }

    /// The status line.
    pub fn activity(&self) -> &Value {
        &self.activity
    }

    /// The open turn, or the last one.
    pub fn turn(&self) -> Option<&Fields> {
        self.turn.as_ref()
    }

    /// Whether a snapshot was asked for and has not come.
    pub fn awaiting_snapshot(&self) -> bool {
        self.awaiting_snapshot
    }

    pub fn item(&self, id: &str) -> Option<&Value> {
        self.items.get(id)
    }

    /// The items in the order they are shown in.
    pub fn items(&self) -> Vec<&Value> {
        let mut items: Vec<&Value> = self.items.values().collect();
        items.sort_by_key(|item| whole_of(&item["ordinal"]));
        items
    }

    /// Replaces everything held with what the Host answered to `GET /live`.
    pub fn apply_snapshot(&mut self, snapshot: &Value) {
        self.epoch = snapshot["epoch"].clone();
        self.lseq = Some(whole_of(&snapshot["lseq"]));
        self.activity = if truthy(&snapshot["activity"]) {
            snapshot["activity"].clone()
        } else {
            idle()
        };
        self.turn = snapshot["turn"]
            .as_object()
            .filter(|turn| !turn.is_empty())
            .cloned();
        self.items = Fields::new();
        for item in snapshot["items"].as_array().into_iter().flatten() {
            if let Some(id) = item["id"].as_str() {
                self.items.insert(id.to_string(), item.clone());
            }
        }
        self.awaiting_snapshot = false;
    }

    /// Applies one `live` event. Answers with what the client must do besides: nothing, or
    /// ask for the snapshot ([`FETCH_LIVE`]), after which events are left alone until it came.
    pub fn apply_event(&mut self, event: &Value) -> Vec<&'static str> {
        if self.awaiting_snapshot {
            return Vec::new();
        }
        let lseq = whole_of(&event["lseq"]);
        let Some(held) = self.lseq else {
            return self.need_snapshot();
        };
        if event["epoch"] != self.epoch {
            return self.need_snapshot();
        }
        if lseq <= held {
            return Vec::new();
        }
        if lseq != held + 1 {
            return self.need_snapshot();
        }
        let ops = event["ops"].as_array().map_or(&[][..], Vec::as_slice);
        if !self.can_apply_ops(ops) {
            return self.need_snapshot();
        }
        for op in ops {
            self.apply_op(op);
        }
        self.lseq = Some(lseq);
        Vec::new()
    }

    /// Checks whether a single operation fits the current view without mutating or cloning it.
    fn can_apply_single(&self, op: &Value) -> bool {
        let name = text_of(&op["op"]);
        if !matches!(name, "upsert" | "append" | "done") {
            return true;
        }
        let Some(id) = op["id"].as_str() else {
            return false;
        };
        match self.items.get(id) {
            None => name == "upsert",
            Some(item) => {
                item.is_object() && op["rev"].as_i64() == Some(whole_of(&item["rev"]) + 1)
            }
        }
    }

    /// Checks whether every operation in `ops` fits the view in order without cloning the view.
    pub(super) fn can_apply_ops(&self, ops: &[Value]) -> bool {
        match ops {
            [] => true,
            [single] => self.can_apply_single(single),
            many => {
                let mut cleared = false;
                let mut turn_id: Option<&Value> = self
                    .turn
                    .as_ref()
                    .map(|turn| turn.get("turn_id").unwrap_or(&Value::Null));
                let mut revs: HashMap<&str, i64> = HashMap::new();
                for op in many {
                    let name = text_of(&op["op"]);
                    match name {
                        "turn" => {
                            let next_id = op["turn"]
                                .as_object()
                                .filter(|turn| !turn.is_empty())
                                .map(|turn| turn.get("turn_id").unwrap_or(&Value::Null));
                            if let (Some(held), Some(new)) = (turn_id, next_id)
                                && held != new
                            {
                                cleared = true;
                                revs.clear();
                            }
                            turn_id = next_id;
                        }
                        "upsert" | "append" | "done" => {
                            let Some(id) = op["id"].as_str() else {
                                return false;
                            };
                            let rev = op["rev"].as_i64();
                            let current = if let Some(&known) = revs.get(id) {
                                Some(known)
                            } else if cleared {
                                None
                            } else if let Some(item) = self.items.get(id) {
                                if !item.is_object() {
                                    return false;
                                }
                                Some(whole_of(&item["rev"]))
                            } else {
                                None
                            };
                            match current {
                                None => {
                                    if name != "upsert" {
                                        return false;
                                    }
                                    let next_rev = rev.unwrap_or_else(|| {
                                        op["item"]
                                            .as_object()
                                            .and_then(|patch| patch.get("rev"))
                                            .map_or(0, whole_of)
                                            + 1
                                    });
                                    revs.insert(id, next_rev);
                                }
                                Some(cur_rev) => {
                                    if rev != Some(cur_rev + 1) {
                                        return false;
                                    }
                                    revs.insert(id, cur_rev + 1);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                true
            }
        }
    }

    fn need_snapshot(&mut self) -> Vec<&'static str> {
        self.awaiting_snapshot = true;
        vec![FETCH_LIVE]
    }

    /// Applies one operation. `false`: it does not fit what is held, so something was missed.
    pub(super) fn apply_op(&mut self, op: &Value) -> bool {
        let name = text_of(&op["op"]);
        match name {
            "status" => {
                self.activity = if truthy(&op["activity"]) {
                    op["activity"].clone()
                } else {
                    idle()
                };
                return true;
            }
            "turn" => {
                let turn = op["turn"]
                    .as_object()
                    .filter(|turn| !turn.is_empty())
                    .cloned();
                let another = match (&self.turn, &turn) {
                    (Some(held), Some(new)) => {
                        held.get("turn_id").unwrap_or(&Value::Null)
                            != new.get("turn_id").unwrap_or(&Value::Null)
                    }
                    _ => false,
                };
                if another {
                    // A new turn: the rows of the last one are in the conversation now.
                    self.items = Fields::new();
                }
                self.turn = turn;
                return true;
            }
            "upsert" | "append" | "done" => {}
            // What is not known is left alone.
            _ => return true,
        }
        let Some(id) = op["id"].as_str() else {
            return false;
        };
        let rev = op["rev"].as_i64();
        match self.items.get(id) {
            None => {
                if name != "upsert" {
                    return false;
                }
                self.items.insert(
                    id.to_string(),
                    json!({"id": id, "kind": op["kind"], "rev": 0}),
                );
            }
            Some(item) => {
                if rev != Some(whole_of(&item["rev"]) + 1) {
                    return false;
                }
            }
        }
        let Some(item) = self.items.get_mut(id).and_then(Value::as_object_mut) else {
            return false;
        };
        match name {
            "upsert" => {
                if let Some(patch) = op["item"].as_object() {
                    merge_patch(item, patch);
                }
            }
            "append" => match text_of(&op["field"]) {
                "text" => {
                    let chunk = text_of(&op["chunk"]);
                    match item.get_mut("text") {
                        Some(Value::String(existing)) => existing.push_str(chunk),
                        _ => {
                            item.insert("text".to_string(), Value::String(chunk.to_string()));
                        }
                    }
                }
                "tool.output" => {
                    let lines = op["lines"].as_array().map_or(&[][..], Vec::as_slice);
                    append_output(item, lines, whole_of(&op["total_lines"]));
                }
                _ => {}
            },
            _ => {
                item.insert("status".to_string(), op["status"].clone());
                for key in ["started_at_ms", "ended_at_ms"] {
                    if let Some(value) = op.get(key) {
                        item.insert(key.to_string(), value.clone());
                    }
                }
                if let Some(patch) = op["item"].as_object() {
                    merge_patch(item, patch);
                }
            }
        }
        let rev = rev.unwrap_or_else(|| item.get("rev").map_or(0, whole_of) + 1);
        item.insert("rev".to_string(), json!(rev));
        true
    }
}
