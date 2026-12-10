use super::*;

impl Hub {
    pub(in crate::live) fn new_op(&mut self, id: &str, kind: &str, fields: Value, now: i64) -> Value {
        self.ordinal += 1;
        let turn_id = self
            .view
            .turn
            .as_ref()
            .and_then(|turn| turn.get("turn_id"))
            .filter(|turn_id| truthy(turn_id))
            .cloned()
            .unwrap_or_else(|| json!(""));
        let mut item = json!({
            "id": id, "conv": self.conv, "turn_id": turn_id, "kind": kind, "status": "running",
            "ordinal": self.ordinal, "started_at_ms": now, "ended_at_ms": null,
        });
        if let (Some(item), Some(fields)) = (item.as_object_mut(), fields.as_object()) {
            for (key, value) in fields {
                item.insert(key.clone(), value.clone());
            }
        }
        json!({"op": "upsert", "conv": self.conv, "id": id, "kind": kind, "rev": 1, "item": item})
    }

    pub(in crate::live) fn upsert_op(&self, id: &str, kind: &str, fields: Value) -> Value {
        let rev = self
            .view
            .items
            .get(id)
            .map_or(0, |item| whole_of(&item["rev"]))
            + 1;
        json!({"op": "upsert", "conv": self.conv, "id": id, "kind": kind, "rev": rev, "item": fields})
    }

    pub(in crate::live) fn done_op(&self, item: &Value, status: &str, now: i64, patch: Option<&Value>) -> Value {
        let started = Some(whole_of(&item["started_at_ms"]))
            .filter(|at| *at != 0)
            .unwrap_or(now);
        let mut op = json!({
            "op": "done", "conv": self.conv, "id": item["id"], "kind": item["kind"],
            "rev": whole_of(&item["rev"]) + 1, "status": status,
            "started_at_ms": started, "ended_at_ms": now,
        });
        if let Some(patch) = patch.filter(|patch| truthy(patch)) {
            op["item"] = patch.clone();
        }
        op
    }

    /// Sends operations as one event, with the status line after them when it changed
    /// (`status_after`, or always when the turn `ended`). What the event says is applied to
    /// the view here, by the reducer the clients run.
    pub(in crate::live) fn emit(&mut self, mut ops: Vec<Value>, status: (bool, &str), now: i64, out: &mut Vec<Value>) {
        let (status_after, ended) = status;
        if !self.view.can_apply_ops(&ops) {
            // An operation the reducer does not take is a fault of this hub. It is not sent:
            // a client could do nothing with it but ask for a snapshot that says the same.
            return;
        }
        let prev_activity = ((status_after || !ended.is_empty())
            && ops.iter().any(|op| text_of(&op["op"]) == "status"))
        .then(|| self.view.activity.clone());
        for op in &ops {
            self.view.apply_op(op);
        }
        if status_after || !ended.is_empty() {
            let old_activity = prev_activity.as_ref().unwrap_or(&self.view.activity);
            let activity = self.activity_of(old_activity, ended, now);
            if changed(old_activity, &activity) {
                let op = json!({"op": "status", "conv": self.conv, "activity": activity});
                self.view.apply_op(&op);
                ops.push(op);
            }
        }
        let lseq = self.view.lseq.unwrap_or(0) + 1;
        self.view.lseq = Some(lseq);
        out.push(json!({
            "type": "live", "agent_id": self.agent_id, "session": self.session,
            "conv": self.conv, "epoch": self.epoch, "lseq": lseq, "server_now_ms": now,
            "ops": ops,
        }));
    }

    /// The status line that follows from the current view: what the turn does now.
    pub(super) fn activity_of(&self, prev_activity: &Value, ended: &str, now: i64) -> Value {
        let nothing = Fields::new();
        let turn = self.view.turn.as_ref().unwrap_or(&nothing);
        let of_turn = |key: &str| turn.get(key).cloned().unwrap_or(Value::Null);
        let mut activity = json!({
            "tool": null, "running_tools": 0, "headline": null, "item_id": null,
            "since_ms": now, "turn_id": of_turn("turn_id"),
            "turn_started_ms": of_turn("started_at_ms"),
        });
        let status = turn.get("status").and_then(Value::as_str);
        if !ended.is_empty() || !matches!(status, None | Some("running")) {
            let last = match ended {
                "" => status.filter(|s| !s.is_empty()).unwrap_or("completed"),
                ended => ended,
            };
            let interrupted = matches!(last, "interrupted" | "failed");
            activity["state"] = json!(if interrupted { "interrupted" } else { "idle" });
            activity["turn_started_ms"] = Value::Null;
            if interrupted {
                let why = turn
                    .get("error")
                    .and_then(|err| err.get("message"))
                    .unwrap_or(&Value::Null);
                activity["headline"] = if truthy(why) {
                    json!(text_of(why))
                } else {
                    json!("Interrupted")
                };
            }
            return activity;
        }
        if let Some(wait) = &self.account_wait {
            activity["state"] = json!("limited");
            activity["headline"] = json!(wait);
            activity["since_ms"] = json!(previous_since(prev_activity, "limited", now));
            return activity;
        }
        // Nothing of an answer has come while the provider is asked again: thinking, in words
        // that say why it takes so long.
        if let Some(retry) = &self.provider_retry {
            activity["state"] = json!("thinking");
            activity["headline"] = json!(retry);
            activity["since_ms"] = json!(previous_since(prev_activity, "thinking", now));
            return activity;
        }
        let mut tool_count = 0usize;
        let mut newest_tool: Option<(i64, &Value)> = None;
        let mut newest_compaction: Option<(i64, &Value)> = None;
        let mut newest_message: Option<(i64, &Value)> = None;
        let mut newest_reasoning: Option<(i64, &Value)> = None;
        for item in self.view.items.values() {
            if !unsettled(item) {
                continue;
            }
            let ord = whole_of(&item["ordinal"]);
            let slot = match text_of(&item["kind"]) {
                "tool" => {
                    tool_count += 1;
                    &mut newest_tool
                }
                "compaction" => &mut newest_compaction,
                "message" => &mut newest_message,
                "reasoning" => &mut newest_reasoning,
                _ => continue,
            };
            if slot.is_none_or(|(best, _)| ord >= best) {
                *slot = Some((ord, item));
            }
        }
        let since = |item: &Value| {
            if truthy(&item["started_at_ms"]) {
                item["started_at_ms"].clone()
            } else {
                json!(now)
            }
        };
        if let Some((_, newest)) = newest_tool {
            let tool = &newest["tool"];
            activity["state"] = json!("tool");
            activity["running_tools"] = json!(tool_count);
            activity["item_id"] = newest["id"].clone();
            activity["since_ms"] = since(newest);
            activity["headline"] = json!(tools::headline(
                text_of(&tool["name"]),
                text_of(&tool["category"]),
                text_of(&tool["label"])
            ));
            activity["tool"] = json!({
                "name": tool["name"], "call_id": tool["call_id"], "label": tool["label"],
                "category": tool["category"], "item_id": newest["id"],
                "started_at_ms": newest["started_at_ms"],
            });
            return activity;
        }
        for (candidate, state) in [
            (newest_compaction, "compacting"),
            (newest_message, "responding"),
            (newest_reasoning, "thinking"),
        ] {
            let Some((_, item)) = candidate else {
                continue;
            };
            activity["state"] = json!(state);
            activity["item_id"] = item["id"].clone();
            activity["since_ms"] = since(item);
            activity["headline"] = match state {
                "compacting" => json!("Compacting"),
                "responding" => json!("Responding"),
                _ if truthy(&item["title"]) => {
                    json!(format!("Thinking: {}", text_of(&item["title"])))
                }
                _ => json!("Thinking"),
            };
            return activity;
        }
        activity["state"] = json!("thinking");
        activity["headline"] = json!("Thinking");
        activity["since_ms"] = json!(previous_since(prev_activity, "thinking", now));
        activity
}

}

/// What `GET /live` answers for an agent of which nothing is shown: an idle, empty view.
/// `names` are its conversation and session, `whose` the agent and this run of the Host.
pub fn empty_snapshot(names: (&str, &str), whose: (&str, &str), now: i64) -> Value {
    let ((conv, session), (agent_id, epoch)) = (names, whose);
    json!({
        "conv": conv, "session": session, "agent_id": agent_id, "epoch": epoch, "lseq": 0,
        "server_now_ms": now,
        "activity": {
            "state": "idle", "tool": null, "running_tools": 0, "headline": null,
            "item_id": null, "since_ms": null, "turn_id": null, "turn_started_ms": null,
        },
        "turn": null, "items": [],
    })
}

/// Since when a state has held: since before, when the status line already said it.
fn previous_since(activity: &Value, state: &str, now: i64) -> i64 {
    if text_of(&activity["state"]) == state && truthy(&activity["since_ms"]) {
        return whole_of(&activity["since_ms"]);
    }
    now
}

/// Whether a status line says something else than the one before it. Since when is not
/// something else by itself.
fn changed(old: &Value, new: &Value) -> bool {
    let (Some(old), Some(new)) = (
        old.as_object().filter(|old| !old.is_empty()),
        new.as_object(),
    ) else {
        return true;
    };
    let differs = |key: &String| {
        key != "since_ms"
            && old.get(key).unwrap_or(&Value::Null) != new.get(key).unwrap_or(&Value::Null)
    };
    old.keys().any(differs) || new.keys().any(differs)
}
