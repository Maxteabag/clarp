//! Live items (docs/live-items.md): a conversation's open turn as items
//! pushed as ops. [`LiveView`] is the client reducer, kept in step with the
//! Host's reference reducer (`server/lib/live_items.py`) by the recorded
//! streams in `contract/live/`.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

use crate::json::Object;

/// The effect asking the client to fetch `GET /live?session=`.
pub const FETCH_LIVE: &str = "fetch_live";
/// `tool.output.tail` holds at most this many lines.
pub const OUTPUT_TAIL_LINES: usize = 50;

pub fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "interrupted")
}

fn idle() -> Object {
    json!({"state": "idle"})
        .as_object()
        .cloned()
        .unwrap_or_default()
}

/// Fields absent stay, `null` clears, objects merge, other values replace.
pub fn merge_patch(target: &mut Object, patch: &Object) {
    for (key, value) in patch {
        match (value, target.get_mut(key)) {
            (Value::Object(patch), Some(Value::Object(existing))) => merge_patch(existing, patch),
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn append_output(item: &mut Object, lines: &[Value], total_lines: i64) {
    let tool = item.entry("tool").or_insert_with(|| json!({}));
    if !tool.is_object() {
        *tool = json!({});
    }
    let tool = tool.as_object_mut().expect("an object");
    let output = tool.entry("output").or_insert(Value::Null);
    if !output.is_object() {
        *output = json!({"tail": [], "total_lines": 0, "truncated": false, "exit_code": null});
    }
    let output = output.as_object_mut().expect("an object");
    let held = match output.get_mut("tail") {
        Some(Value::Array(tail)) => {
            tail.extend(lines.iter().cloned());
            let keep = tail.len().saturating_sub(OUTPUT_TAIL_LINES);
            if keep > 0 {
                tail.drain(..keep);
            }
            tail.len() as i64
        }
        _ => {
            let start = lines.len().saturating_sub(OUTPUT_TAIL_LINES);
            let tail = lines[start..].to_vec();
            let len = tail.len() as i64;
            output.insert("tail".into(), Value::Array(tail));
            len
        }
    };
    output.insert("total_lines".into(), json!(total_lines));
    output.insert("truncated".into(), json!(total_lines > held));
}

/// Whether `turn` is one for other agents (`audience` `agents`, Host
/// contract 108); a turn without an audience is the user's.
pub fn for_agents(turn: Option<&Object>) -> bool {
    turn.and_then(|t| t.get("audience"))
        .and_then(Value::as_str)
        .is_some_and(|a| a.trim().eq_ignore_ascii_case("agents"))
}

fn turn_id(turn: Option<&Object>) -> &str {
    turn.and_then(|t| t.get("turn_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// What a turn wrote for other agents (docs/protocol.md "Live rows follow
/// the same rule"; docs/live-items.md §1.4). A turn for other agents the
/// user never saw is all theirs. Once the user has seen a turn, what was
/// shown stays shown, also when the turn goes back to other agents
/// (`turn_audience_returns`, Rust Host contract 164): only the items that
/// begin while it is theirs again are theirs, and they stay theirs when the
/// user steps in once more, as their `/log` rows stay `agents`.
#[derive(Debug, Clone, Default)]
struct Veil {
    /// Turns the user has seen (`audience` `user`), newest last.
    seen: VecDeque<String>,
    /// Items that began in a seen turn while it was for other agents.
    items: HashSet<String>,
}

/// How many seen turns a view remembers (more than it retires).
const SEEN_TURNS: usize = 64;

impl Veil {
    fn seen(&self, turn: &str) -> bool {
        !turn.is_empty() && self.seen.iter().any(|t| t == turn)
    }
    /// The turn as it stands now.
    fn follow(&mut self, turn: Option<&Object>) {
        let id = turn_id(turn);
        if turn.is_none() || id.is_empty() || for_agents(turn) || self.seen(id) {
            return;
        }
        self.seen.push_back(id.to_owned());
        if self.seen.len() > SEEN_TURNS {
            self.seen.pop_front();
        }
    }
    /// Item `id` began while the turn stood as `turn`.
    fn begin(&mut self, turn: Option<&Object>, id: &str) {
        if for_agents(turn) && self.seen(turn_id(turn)) {
            self.items.insert(id.to_owned());
        }
    }
}

/// One conversation's live state, built from snapshots and events.
#[derive(Debug, Clone)]
pub struct LiveView {
    epoch: Option<String>,
    lseq: Option<i64>,
    activity: Object,
    turn: Option<Object>,
    /// The agent's own turn while a conversation fork's turn is `turn`
    /// (`conversation_fork`, contract 153): `{turn_id, audience, status,
    /// started_at_ms, tool_count, activity}`; None when absent or null.
    main_turn: Option<Object>,
    items: HashMap<String, Object>,
    awaiting_snapshot: bool,
    /// Events that came while a `GET /live` was outstanding: those above
    /// the snapshot's lseq apply once it lands. The snapshot may have been
    /// taken before they happened, and nothing else may follow them.
    held_back: VecDeque<Object>,
    tool_explanations: Option<Object>,
    /// Host clock minus this machine's, from the last `server_now_ms`.
    clock_offset_ms: i64,
    /// Bumped on every applied snapshot or event (what the views compare).
    generation: u64,
    /// Turns a newer one replaced, with their items (oldest first): history
    /// folds them as they read live.
    retired: VecDeque<(Object, Vec<Object>)>,
    veil: Veil,
}

/// How many replaced turns a view keeps.
const RETIRED_TURNS: usize = 32;
/// How many events a view keeps while a snapshot is outstanding; past
/// that the oldest go, and the gap they leave asks for a snapshot again.
const HELD_BACK: usize = 512;

impl Default for LiveView {
    fn default() -> Self {
        Self {
            epoch: None,
            lseq: None,
            activity: idle(),
            turn: None,
            main_turn: None,
            items: HashMap::new(),
            awaiting_snapshot: false,
            held_back: VecDeque::new(),
            tool_explanations: None,
            clock_offset_ms: 0,
            generation: 0,
            retired: VecDeque::new(),
            veil: Veil::default(),
        }
    }
}

impl LiveView {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn epoch(&self) -> Option<&str> {
        self.epoch.as_deref()
    }
    pub fn lseq(&self) -> Option<i64> {
        self.lseq
    }
    pub fn activity(&self) -> &Object {
        &self.activity
    }
    pub fn turn(&self) -> Option<&Object> {
        self.turn.as_ref()
    }
    /// The agent's own turn beside a conversation fork's (`main_turn`).
    pub fn main_turn(&self) -> Option<&Object> {
        self.main_turn.as_ref()
    }
    /// A `GET /live` is outstanding: events wait until it lands.
    pub fn awaiting_snapshot(&self) -> bool {
        self.awaiting_snapshot
    }
    /// The Host's tool-explanation setting, as the last snapshot said.
    pub fn tool_explanations(&self) -> Option<&Object> {
        self.tool_explanations.as_ref()
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Every item, sorted by `ordinal` (ties by id, so the order is stable).
    pub fn items(&self) -> Vec<&Object> {
        fn item_id(i: &Object) -> &str {
            i.get("id").and_then(Value::as_str).unwrap_or_default()
        }
        let mut items: Vec<&Object> = self.items.values().collect();
        items.sort_by(|a, b| {
            let ordinal = |i: &Object| i.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
            ordinal(a)
                .cmp(&ordinal(b))
                .then_with(|| item_id(a).cmp(item_id(b)))
        });
        items
    }
    pub fn item(&self, id: &str) -> Option<&Object> {
        self.items.get(id)
    }
    /// A turn a newer one replaced and its items, sorted by `ordinal`.
    pub fn retired(&self, turn_id: &str) -> Option<(&Object, Vec<&Object>)> {
        let (turn, items) = self
            .retired
            .iter()
            .rev()
            .find(|(turn, _)| turn.get("turn_id").and_then(Value::as_str) == Some(turn_id))?;
        Some((turn, items.iter().collect()))
    }

    /// Whether `item` of `turn` (the open turn, or one it retired) was
    /// written for other agents: a chat that hides coordination between
    /// agents leaves it out ([`Veil`]).
    pub fn veiled(&self, turn: &Object, item: &Object) -> bool {
        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        self.veil.items.contains(id)
            || (for_agents(Some(turn)) && !self.veil.seen(turn_id(Some(turn))))
    }

    /// Forgets veiled items neither the open turn nor a retired one holds.
    fn prune_veil(&mut self) {
        if self.veil.items.is_empty() {
            return;
        }
        let held: HashSet<&str> = self
            .items
            .keys()
            .map(String::as_str)
            .chain(self.retired.iter().flat_map(|(_, items)| {
                items
                    .iter()
                    .filter_map(|i| i.get("id").and_then(Value::as_str))
            }))
            .collect();
        self.veil.items.retain(|id| held.contains(id.as_str()));
    }

    /// Retired live turns remain available until /log has caught up.
    pub fn retired_turns(&self) -> impl Iterator<Item = (&Object, &[Object])> {
        self.retired
            .iter()
            .map(|(turn, items)| (turn, items.as_slice()))
    }

    /// Keeps the held turn and its items when `next` is another turn.
    fn retire(&mut self, next: Option<&Object>) {
        fn obj_turn_id(t: &Object) -> Option<&str> {
            t.get("turn_id").and_then(Value::as_str)
        }
        let Some(held) = self.turn.as_ref() else {
            return;
        };
        let Some(held_id) = obj_turn_id(held) else {
            return;
        };
        if next.is_none_or(|n| obj_turn_id(n) == Some(held_id)) {
            return;
        }
        let held = held.clone();
        let items = self.items().into_iter().cloned().collect();
        self.retired
            .retain(|(turn, _)| obj_turn_id(turn) != obj_turn_id(&held));
        self.retired.push_back((held, items));
        if self.retired.len() > RETIRED_TURNS {
            self.retired.pop_front();
        }
    }

    /// Host time now, by this machine's clock corrected with the last
    /// `server_now_ms` (what a running item's elapsed time ticks from).
    pub fn host_now_ms(&self, local_now_ms: i64) -> i64 {
        local_now_ms + self.clock_offset_ms
    }
    /// Records the Host clock an event or snapshot carried.
    pub fn observe_clock(&mut self, server_now_ms: i64, local_now_ms: i64) {
        if server_now_ms > 0 {
            self.clock_offset_ms = server_now_ms - local_now_ms;
        }
    }

    /// The client asked for `GET /live` on its own (opening a chat): events
    /// wait for it as they do after a gap.
    pub fn expect_snapshot(&mut self) {
        self.awaiting_snapshot = true;
    }
    /// The fetch failed: the next event may ask again.
    pub fn snapshot_failed(&mut self) {
        self.awaiting_snapshot = false;
        self.held_back.clear();
    }

    /// Replaces the state with a `GET /live` answer and holds its lseq,
    /// then applies the events that came while it was outstanding and are
    /// newer than it; returns the effects those ask for ([`FETCH_LIVE`]).
    pub fn apply_snapshot(&mut self, snapshot: &Object) -> Vec<&'static str> {
        // A snapshot of this epoch below the lseq held was taken before
        // events this view already applied (two fetches crossed): it would
        // put the view back, so only what waited for it goes on.
        let epoch = snapshot.get("epoch").and_then(Value::as_str);
        let stale = epoch.is_some()
            && epoch == self.epoch.as_deref()
            && snapshot
                .get("lseq")
                .and_then(Value::as_i64)
                .zip(self.lseq)
                .is_some_and(|(lseq, held)| lseq < held);
        if stale {
            self.awaiting_snapshot = false;
            return self.apply_held_back();
        }
        self.epoch = snapshot
            .get("epoch")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.lseq = snapshot.get("lseq").and_then(Value::as_i64);
        self.activity = snapshot
            .get("activity")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(idle);
        let next = snapshot.get("turn").and_then(Value::as_object);
        self.retire(next);
        // Items of the same turn this view did not hold began while it
        // stood as the snapshot says.
        let same = turn_id(self.turn.as_ref()) == turn_id(next);
        let known: HashSet<String> = if same {
            self.items.keys().cloned().collect()
        } else {
            HashSet::new()
        };
        self.turn = next.cloned();
        self.veil.follow(self.turn.as_ref());
        self.main_turn = snapshot
            .get("main_turn")
            .and_then(Value::as_object)
            .cloned();
        self.items = snapshot
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter_map(|item| Some((item.get("id")?.as_str()?.to_owned(), item.clone())))
            .collect();
        let fresh: Vec<String> = self
            .items
            .keys()
            .filter(|id| !known.contains(*id))
            .cloned()
            .collect();
        for id in fresh {
            self.veil.begin(self.turn.as_ref(), &id);
        }
        self.prune_veil();
        if let Some(settings) = snapshot.get("tool_explanations").and_then(Value::as_object) {
            self.tool_explanations = Some(settings.clone());
        }
        self.awaiting_snapshot = false;
        self.generation += 1;
        self.apply_held_back()
    }

    /// The events that waited for a snapshot, applied by §3's rules: one
    /// that leaves a gap asks again, and the rest wait for that one.
    fn apply_held_back(&mut self) -> Vec<&'static str> {
        let mut effects = Vec::new();
        for event in std::mem::take(&mut self.held_back) {
            effects.extend(self.apply_event(&event));
        }
        effects
    }

    /// Applies one `live` event by §3's rules; returns the effects the
    /// client must run ([`FETCH_LIVE`]). An event is applied whole or not
    /// at all.
    pub fn apply_event(&mut self, event: &Object) -> Vec<&'static str> {
        if self.awaiting_snapshot {
            if self.held_back.len() >= HELD_BACK {
                self.held_back.pop_front();
            }
            self.held_back.push_back(event.clone());
            return Vec::new();
        }
        let lseq = event.get("lseq").and_then(Value::as_i64).unwrap_or(0);
        let Some(held) = self.lseq else {
            return self.need_snapshot();
        };
        if event.get("epoch").and_then(Value::as_str) != self.epoch.as_deref() {
            return self.need_snapshot();
        }
        if lseq <= held {
            return Vec::new();
        }
        if lseq != held + 1 {
            return self.need_snapshot();
        }
        let ops = event
            .get("ops")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        // Validate every op before mutating so an inconsistent event leaves
        // state untouched without deep-cloning `self.items` on every token.
        let Some(final_turn) = validate_ops(self.turn.as_ref(), &self.items, ops) else {
            return self.need_snapshot();
        };
        if let Some(next_turn) = final_turn {
            self.retire(next_turn);
        }
        let mut items_cleared = false;
        for op in ops {
            let Some(op) = op.as_object() else { continue };
            let name = op.get("op").and_then(Value::as_str).unwrap_or_default();
            // The agent's own turn beside a fork's: replaced whole (null: gone).
            if name == "main_turn" {
                self.main_turn = op.get("main_turn").and_then(Value::as_object).cloned();
                continue;
            }
            let id = op.get("id").and_then(Value::as_str).unwrap_or_default();
            let begins = name == "upsert" && !id.is_empty() && !self.items.contains_key(id);
            items_cleared |=
                apply_op_in_place(&mut self.activity, &mut self.turn, &mut self.items, op);
            if name == "turn" {
                self.veil.follow(self.turn.as_ref());
            } else if begins {
                self.veil.begin(self.turn.as_ref(), id);
            }
        }
        if items_cleared || final_turn.is_some() {
            self.prune_veil();
        }
        self.lseq = Some(lseq);
        self.generation += 1;
        Vec::new()
    }

    fn need_snapshot(&mut self) -> Vec<&'static str> {
        self.awaiting_snapshot = true;
        vec![FETCH_LIVE]
    }
}

/// Read-only pre-validation of `ops`: returns `None` when any op would fail
/// (revision out of step or patch for an unknown item), or `Some(final_turn)`
/// where `final_turn` is `Some(next)` if any `"turn"` op ran in `ops`.
fn validate_ops<'t, 'a: 't>(
    turn: Option<&'t Object>,
    items: &HashMap<String, Object>,
    ops: &'a [Value],
) -> Option<Option<Option<&'a Object>>> {
    let mut cur_turn: Option<&'t Object> = turn;
    let mut turn_changed: Option<Option<&'a Object>> = None;
    let mut cleared = false;
    let mut touched: HashMap<&'a str, i64> = HashMap::new();
    for op in ops {
        let Some(op) = op.as_object() else { continue };
        let name = op.get("op").and_then(Value::as_str).unwrap_or_default();
        match name {
            "status" | "main_turn" => continue,
            "turn" => {
                let next = op.get("turn").and_then(Value::as_object);
                if let (Some(held), Some(new)) = (cur_turn, next)
                    && held.get("turn_id") != new.get("turn_id")
                {
                    cleared = true;
                    touched.clear();
                }
                cur_turn = next;
                turn_changed = Some(next);
                continue;
            }
            "upsert" | "append" | "done" => {}
            _ => continue,
        }
        let Some(id) = op.get("id").and_then(Value::as_str) else {
            continue;
        };
        let rev = op.get("rev").and_then(Value::as_i64);
        let existing = if let Some(&r) = touched.get(id) {
            Some(r)
        } else if cleared {
            None
        } else {
            items
                .get(id)
                .map(|item| item.get("rev").and_then(Value::as_i64).unwrap_or(0))
        };
        let next_rev = match existing {
            Some(held) => {
                if rev != Some(held + 1) {
                    return None;
                }
                rev.unwrap_or(held + 1)
            }
            None if name != "upsert" => return None,
            None => {
                let patch_rev = op
                    .get("item")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("rev"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                rev.unwrap_or(patch_rev + 1)
            }
        };
        touched.insert(id, next_rev);
    }
    Some(turn_changed)
}

/// Applies one pre-validated op in place. Returns true when `items` was cleared.
fn apply_op_in_place(
    activity: &mut Object,
    turn: &mut Option<Object>,
    items: &mut HashMap<String, Object>,
    op: &Object,
) -> bool {
    let name = op.get("op").and_then(Value::as_str).unwrap_or_default();
    match name {
        "status" => {
            *activity = op
                .get("activity")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(idle);
            return false;
        }
        "turn" => {
            let next = op.get("turn").and_then(Value::as_object).cloned();
            let mut cleared = false;
            // A new turn: the last one's items now live in /log.
            if let (Some(held), Some(new)) = (turn.as_ref(), next.as_ref())
                && held.get("turn_id") != new.get("turn_id")
            {
                items.clear();
                cleared = true;
            }
            *turn = next;
            return cleared;
        }
        "upsert" | "append" | "done" => {}
        // Unknown ops are ignored.
        _ => return false,
    }
    let Some(id) = op.get("id").and_then(Value::as_str) else {
        return false;
    };
    let rev = op.get("rev").and_then(Value::as_i64);
    let item = match items.get_mut(id) {
        Some(item) => item,
        None => {
            let kind = op.get("kind").cloned().unwrap_or(Value::Null);
            let mut created = Object::with_capacity(4);
            created.insert("id".into(), Value::String(id.to_owned()));
            created.insert("kind".into(), kind);
            created.insert("rev".into(), json!(0));
            items.insert(id.to_owned(), created);
            items.get_mut(id).expect("just inserted")
        }
    };
    let before = if name == "append" {
        None
    } else {
        Some(item.get("status").cloned().unwrap_or(Value::Null))
    };
    let settled = before
        .as_ref()
        .is_some_and(|b| is_terminal(b.as_str().unwrap_or_default()));
    let patch = op.get("item").and_then(Value::as_object);
    match name {
        "upsert" => {
            if let Some(patch) = patch {
                merge_patch(item, patch);
            }
        }
        "append" => match op.get("field").and_then(Value::as_str) {
            Some("text") => {
                let chunk = op.get("chunk").and_then(Value::as_str).unwrap_or_default();
                match item.get_mut("text") {
                    Some(Value::String(existing)) => existing.push_str(chunk),
                    _ => {
                        item.insert("text".into(), Value::String(chunk.to_owned()));
                    }
                }
            }
            Some("tool.output") => {
                if let Some(lines) = op.get("lines").and_then(Value::as_array) {
                    append_output(
                        item,
                        lines,
                        op.get("total_lines").and_then(Value::as_i64).unwrap_or(0),
                    );
                } else {
                    append_output(
                        item,
                        &[],
                        op.get("total_lines").and_then(Value::as_i64).unwrap_or(0),
                    );
                }
            }
            _ => {}
        },
        _ => {
            item.insert(
                "status".into(),
                op.get("status").cloned().unwrap_or(Value::Null),
            );
            for key in ["started_at_ms", "ended_at_ms"] {
                if let Some(value) = op.get(key) {
                    item.insert(key.into(), value.clone());
                }
            }
            if let Some(patch) = patch {
                merge_patch(item, patch);
            }
        }
    }
    // Terminal statuses are final: nothing moves a settled item back.
    if settled
        && !is_terminal(
            item.get("status")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        && let Some(before) = before
    {
        item.insert("status".into(), before);
    }
    item.insert(
        "rev".into(),
        json!(rev.unwrap_or_else(|| item.get("rev").and_then(Value::as_i64).unwrap_or(0) + 1)),
    );
    false
}
