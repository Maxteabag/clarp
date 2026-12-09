use serde_json::{Value, json};

use super::{
    Glimpse, Hub, LINE_SIGNS, OUTPUT_PACE_MS, OUTPUT_TAIL_LINES, ToolStart, diff_stats,
    output_tail, preview, reasoning_title, text_of, unsettled, whole_of,
};
use crate::{python, tools};

impl Hub {
    // --- items ---

    /// What a backend saw, made into items. `turn_id` is the turn that it saw it of: what a
    /// turn that is over still says is left out, never given to the turn after it.
    pub fn show(&mut self, glimpse: &Glimpse, turn_id: Option<&str>, now: i64) -> Vec<Value> {
        match glimpse {
            Glimpse::Message { id, text, row } => {
                let phase = row.as_ref().map(|_| "final");
                self.message_text(id, text, (phase, row.as_deref()), turn_id, now)
            }
            Glimpse::Reasoning { id, text } => self.reasoning_text(id, text, turn_id, now),
            Glimpse::Tool {
                id,
                call_id,
                name,
                input,
                whole,
            } => {
                let described = tools::describe(name, input);
                let shown = whole.then(|| preview(input));
                let start = ToolStart {
                    name,
                    call_id,
                    category: described.category,
                    label: &described.label,
                    command: described.command.as_deref(),
                    input_preview: shown.as_ref(),
                };
                let mut out = self.tool_start(id, &start, "running", turn_id, now);
                if let Some(diff) = whole.then(|| diff_stats(name, input)).flatten() {
                    let fields = json!({"tool": {"diff": diff}});
                    out.extend(self.patch(id, &fields, turn_id, now));
                }
                out
            }
            Glimpse::Output { id, lines, total } => {
                self.tool_output(id, lines, *total, turn_id, now);
                Vec::new()
            }
            Glimpse::Patch { id, fields } => self.patch(id, fields, turn_id, now),
            Glimpse::Settled {
                id,
                failed,
                exit_code,
            } => self.end_tool(id, *failed, *exit_code, turn_id, now),
            Glimpse::Returned {
                id,
                content,
                failed,
                exit_code,
            } => {
                let mut out = Vec::new();
                if !self.has_item(id) {
                    return out;
                }
                let (tail, total) = output_tail(content);
                if !tail.is_empty() {
                    self.tool_output(id, &tail, total, turn_id, now);
                }
                out.extend(self.end_tool(id, *failed, *exit_code, turn_id, now));
                out
            }
            Glimpse::Done { id } => self.done(id, "completed", None, turn_id, now),
            Glimpse::Plan { prefix, steps } => {
                // One plan to a turn, replaced whole each time it is told.
                let held = self.view.turn.as_ref().and_then(|turn| turn.get("turn_id"));
                let id = format!("{prefix}:{}:plan", held.map_or("", text_of));
                // A plan that changes is work: what was said before it was said along the
                // way. One told again with the same steps is not.
                let changed = self
                    .view
                    .items
                    .get(&id)
                    .is_none_or(|item| &item["plan"]["steps"] != steps);
                if changed && self.open(turn_id) {
                    self.pending = None;
                }
                let fields = json!({"plan": {"steps": steps}});
                self.item(&id, "plan", &fields, turn_id, now)
            }
            Glimpse::Compacting { prefix, over } => {
                let held = self.view.turn.as_ref().and_then(|turn| turn.get("turn_id"));
                let id = format!("{prefix}:{}:compaction", held.map_or("", text_of));
                if *over {
                    self.done(&id, "completed", None, turn_id, now)
                } else {
                    self.item(
                        &id,
                        "compaction",
                        &json!({"status": "running"}),
                        turn_id,
                        now,
                    )
                }
            }
        }
    }

    /// A message as it stands now. `first` is how it is made when it is new: its phase
    /// (`final` unless said otherwise) and the row of the conversation it is written into.
    pub fn message_text(
        &mut self,
        id: &str,
        text: &str,
        first: (Option<&str>, Option<&str>),
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let (phase, row) = first;
        // In a hub whose messages grow into answers, none is an answer before the turn says.
        let phase = if self.grows {
            "commentary"
        } else {
            phase.filter(|phase| !phase.is_empty()).unwrap_or("final")
        };
        let mut out = Vec::new();
        // As its row will show it: no hidden block, and no half-written tag at its end
        // (issue 824). The item and the row never disagree.
        let shown = clarp_speech::markup::growing_display(text);
        self.grow_text(
            (id, "message"),
            &shown,
            || json!({"phase": phase, "row_id": row}),
            turn_id,
            now,
            &mut out,
        );
        out
    }

    /// The summary of the model's thinking as it stands now. Its headline is told when it
    /// has one, and again when it changes.
    pub fn reasoning_text(
        &mut self,
        id: &str,
        text: &str,
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        self.grow_text(
            (id, "reasoning"),
            text,
            || json!({"title": null}),
            turn_id,
            now,
            &mut out,
        );
        if !self.open(turn_id) {
            return out;
        }
        let Some(item) = self.view.items.get(id) else {
            return out;
        };
        let title = if unsettled(item) {
            // `grow_text` ensured the item's committed text plus any pending suffix equals `text`.
            reasoning_title(text)
        } else {
            match self.pending_text.get(id).filter(|p| !p.is_empty()) {
                Some(pending) => {
                    let full = format!("{}{}", text_of(&item["text"]), pending);
                    reasoning_title(&full)
                }
                None => reasoning_title(text_of(&item["text"])),
            }
        };
        let Some(title) = title else {
            return out;
        };
        if item["title"].as_str() != Some(title.as_str()) {
            self.flush(now, &mut out);
            let op = self.upsert_op(id, "reasoning", json!({"title": title}));
            self.emit(vec![op], (true, ""), now, &mut out);
        }
        out
    }

    /// A tool call is shown, or shown again with more known of it. Tools that look at things
    /// (reading, listing, searching) one after another are one group.
    pub fn tool_start(
        &mut self,
        id: &str,
        start: &ToolStart<'_>,
        status: &str,
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(turn_id) {
            return out;
        }
        let group = if matches!(start.category, "read" | "list" | "search") {
            Some(
                self.explore_group
                    .get_or_insert_with(|| format!("explore:{id}"))
                    .clone(),
            )
        } else {
            self.explore_group = None;
            None
        };
        self.flush(now, &mut out);
        let known = self
            .view
            .items
            .get(id)
            .map(|item| item["tool"]["group"].clone());
        let mut tool = json!({
            "name": start.name, "call_id": start.call_id, "category": start.category,
            "group": group, "label": start.label, "command": start.command,
            "input_preview": start.input_preview.cloned().unwrap_or_default(),
        });
        let mut ops = Vec::new();
        match known {
            Some(group) => {
                tool["group"] = group;
                ops.push(self.upsert_op(id, "tool", json!({"status": status, "tool": tool})));
            }
            None => {
                tool["explain"] = Value::Null;
                tool["output"] = Value::Null;
                tool["diff"] = Value::Null;
                // What was said before a tool call was narration, not the answer. A hub whose
                // messages grow into answers sends nothing for it: they never were answers, and
                // one that was decided stays one.
                self.pending = None;
                let said: Vec<String> = if self.grows {
                    Vec::new()
                } else {
                    self.view
                        .items()
                        .into_iter()
                        .filter(|item| {
                            text_of(&item["kind"]) == "message"
                                && text_of(&item["phase"]) == "final"
                        })
                        .map(|item| text_of(&item["id"]).to_string())
                        .collect()
                };
                for message in said.iter().rev() {
                    ops.push(self.upsert_op(message, "message", json!({"phase": "commentary"})));
                }
                ops.push(self.new_op(id, "tool", json!({"status": status, "tool": tool}), now));
                if let Some(held) = self.view.turn.clone().filter(|turn| !turn.is_empty()) {
                    let count = held.get("tool_count").map_or(0, whole_of) + 1;
                    let mut turn = held;
                    turn.insert("tool_count".to_string(), json!(count));
                    ops.push(json!({"op": "turn", "conv": self.conv, "turn": turn}));
                }
            }
        }
        self.emit(ops, (true, ""), now, &mut out);
        out
    }

    fn end_tool(
        &mut self,
        id: &str,
        failed: bool,
        exit_code: Option<i64>,
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let status = if failed { "failed" } else { "completed" };
        let patch = json!({"tool":{"output":{"exit_code":exit_code.unwrap_or(i64::from(failed))}}});
        self.done(id, status, Some(&patch), turn_id, now)
    }

    /// A tool printed lines. `total_lines` counts every line it printed so far. Nothing is
    /// sent at once: the lines are held back and go out with [`Hub::fire`] or with the next
    /// thing that happens.
    pub fn tool_output(
        &mut self,
        id: &str,
        lines: &[String],
        total_lines: i64,
        turn_id: Option<&str>,
        now: i64,
    ) {
        if !self.open(turn_id) || !self.view.items.contains_key(id) {
            return;
        }
        let (mut held, _) = self.pending_output.remove(id).unwrap_or_default();
        held.extend(
            lines
                .iter()
                .map(|line| python::first(line, LINE_SIGNS).to_string()),
        );
        let keep_from = held.len().saturating_sub(OUTPUT_TAIL_LINES);
        let held = held.split_off(keep_from);
        self.pending_output
            .insert(id.to_string(), (held, total_lines));
        self.remember(id);
        self.arm(OUTPUT_PACE_MS, now);
    }

    /// Fields are merged into an item: a diff, the steps of a plan, an explanation.
    pub fn patch(
        &mut self,
        id: &str,
        fields: &Value,
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(turn_id) || !self.view.items.contains_key(id) {
            return out;
        }
        self.flush(now, &mut out);
        let kind = self.kind_of(id);
        let op = self.upsert_op(id, &kind, fields.clone());
        self.emit(vec![op], (false, ""), now, &mut out);
        out
    }

    /// An item of any kind is made, or changed when it is there: a plan, a diff, a compaction.
    pub fn item(
        &mut self,
        id: &str,
        kind: &str,
        fields: &Value,
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(turn_id) {
            return out;
        }
        self.flush(now, &mut out);
        let op = if self.view.items.contains_key(id) {
            self.upsert_op(id, kind, fields.clone())
        } else {
            self.new_op(id, kind, fields.clone(), now)
        };
        self.emit(vec![op], (true, ""), now, &mut out);
        out
    }

    /// An item settled. One that settled before stays as it settled.
    pub fn done(
        &mut self,
        id: &str,
        status: &str,
        patch: Option<&Value>,
        turn_id: Option<&str>,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(turn_id) || !self.view.items.get(id).is_some_and(unsettled) {
            return out;
        }
        self.flush(now, &mut out);
        let Some(item) = self.view.items.get(id) else {
            return out;
        };
        let op = self.done_op(item, status, now, patch);
        self.emit(vec![op], (true, ""), now, &mut out);
        out
    }

    /// Everything that still runs is settled, and the turn goes on: an attempt of the turn
    /// ended and another will follow, which shows its own items.
    pub fn settle(&mut self, status: &str, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if self.current_turn_id().is_none() {
            return out;
        }
        self.flush(now, &mut out);
        let ops: Vec<Value> = self
            .view
            .items()
            .into_iter()
            .filter(|item| unsettled(item))
            .map(|item| self.done_op(item, status, now, None))
            .collect();
        if !ops.is_empty() {
            self.emit(ops, (true, ""), now, &mut out);
        }
        out
    }

    /// The moment [`Hub::due_ms`] named has come: what was held back is sent.
    pub fn fire(&mut self, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        self.flush(now, &mut out);
        out
    }

}
