//! How live items read in a transcript (docs/live-items.md §7.3–7.6): the
//! status line, one entry per item row in ordinal order (explore groups as
//! one), the fold of a settled turn, and which items durable `/log` rows
//! have taken over. Pure: the window turns entries into rows.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::i18n::{self, format};
use crate::json::Object;
use crate::live::LiveView;
use crate::protocol::Message;
use crate::tr;

// i18n-screen: chat transcript (live work)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Message,
    Reasoning,
    Tool,
    Explore,
    Plan,
    Diff,
    Compaction,
    Fold,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Message => "message",
            Kind::Reasoning => "reasoning",
            Kind::Tool => "tool",
            Kind::Explore => "explore",
            Kind::Plan => "plan",
            Kind::Diff => "diff",
            Kind::Compaction => "compaction",
            Kind::Fold => "fold",
        }
    }
}

/// One transcript row of the open turn.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Entry {
    /// `live:<item id>`, `live:explore:<group id>`, `live:fold:<turn id>`:
    /// the row's identity, what the keyboard selects and expansion is kept by.
    pub key: String,
    pub kind: Kind,
    /// The items the row stands for (a group's members, the fold's items).
    pub items: Vec<String>,
    /// pending, running, completed, failed, interrupted.
    pub status: String,
    /// The first line: verb and label ("Running npm test"), empty for a message.
    pub title: String,
    /// The right side: elapsed, duration, exit code, diff stats.
    pub meta: String,
    /// The second line: the explanation, or with explanations off the command.
    pub secondary: String,
    /// Keep a line for an explanation that has not arrived.
    pub reserve_secondary: bool,
    /// The explanation is on its way: the reserved line says so.
    pub explaining: bool,
    /// Monospace lines: an output tail, a diff, a plan's steps, members.
    pub lines: Vec<String>,
    /// What `lines` leaves out ("+808 lines").
    pub more: String,
    /// A message's Markdown: its written part (#823).
    pub text: String,
    /// A message's spoken part, drawn as a quiet summary line above its
    /// Markdown; empty when it has none or is only spoken (#823).
    pub spoken_text: String,
    pub phase: String,
    /// A message that carried speech (a `<speak>` block the user heard):
    /// commentary that did stays in view, above the work row (#653).
    pub spoken: bool,
    pub expandable: bool,
    pub expanded: bool,
    /// The items' revisions summed: a row changes only when this does.
    pub rev: i64,
    /// The durable `/log` row that took over this message: it shows here,
    /// in the item's place.
    pub row: String,
    /// When the earliest of its items began (Host time): no row written
    /// before then goes below it.
    pub started_at_ms: Option<i64>,
    /// The key that stops the agent, drawn as Stop inside the row (a
    /// stalled turn's Running box, #702); empty for none.
    pub stop: String,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The Host explains tool items (`tool_explanations.enabled`).
    pub explanations: bool,
    /// Entry keys the reader opened.
    pub expanded: HashSet<String>,
    /// Host time now (`LiveView::host_now_ms`), for running items.
    pub host_now_ms: i64,
    /// Fold the running turn's work into one `Working · N tools` row
    /// (Tool activity Grouped and Hide when done, #653).
    pub fold_running: bool,
    /// Leave a settled turn's work row out (Hide when done): its messages,
    /// and what failed or stopped, stay.
    pub hide_settled: bool,
    /// Always visible (#653): commentary (the agent's lines between tools,
    /// phase `commentary`) stays in its place instead of folding into the
    /// work row as a working detail. The final reply never folds.
    pub show_commentary: bool,
    /// The chat hides coordination between agents (its `/log` was read
    /// hidden): what a turn wrote for other agents is left out
    /// ([`LiveView::veiled`]).
    pub veil: bool,
    /// Conversation view: the turn's work stays one piece (its Running box
    /// holds all of it), never split at a message read into it.
    pub whole_turn: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Presented {
    pub entries: Vec<Entry>,
    /// `/log` live rows whose text an item shows instead.
    pub hidden_rows: Vec<String>,
    /// Item id → the durable row that took it over.
    pub taken_over: HashMap<String, String>,
    /// Durable rows whose every part an entry shows: not shown themselves.
    pub absorbed_rows: Vec<String>,
    /// Tool and cell ids entries show: left out of the durable rows.
    pub stripped_calls: HashSet<String>,
    /// The open turn and when it began (Host time).
    pub turn_id: String,
    pub started_at_ms: Option<i64>,
    /// The turn's own durable rows: they never push its place.
    pub own_rows: HashSet<String>,
    /// The `/log` rows of the messages read into the turn as it ran, oldest
    /// first (`read_rows`, feature `live_read_rows`, Rust Host contract
    /// 185): its working line goes below the last of them.
    pub read_rows: Vec<String>,
}

impl Presented {
    /// Where the turn's rows go among the chat's rows (§7.3): after the
    /// prompt that started it and every row from before it began, before
    /// the first row written after that.
    pub fn anchor(&self, rows: &[&Message]) -> usize {
        let Some(started) = self.started_at_ms else { return rows.len() };
        // The prompt carries the turn's id: whatever its time, the turn
        // goes after it.
        let from = rows.iter().position(|r| r.role == "user" && !self.turn_id.is_empty() && r.trace_id == self.turn_id).map_or(0, |i| i + 1);
        rows.iter()
            .skip(from)
            .position(|r| {
                // A send from this client not yet returned by /log carries the
                // local clock, not a Host time; it was sent after this turn
                // began, so the turn stays above it until read into it.
                (r.sent_here && !r.pending && !self.own_rows.contains(&r.id))
                    || (self.pushes(r) && written(r).is_some_and(|ms| ms > started))
            })
            .map_or(rows.len(), |i| from + i)
    }

    /// Where each entry goes among the chat's rows, in entry order: at the
    /// turn's place, and below every row not its own written before the
    /// entry began. A turn the Host never settled (its agent died) whose
    /// items go on under newer prompts splits at them.
    ///
    /// The turn's working line (its running work row or Running box) goes
    /// below the last message read into the turn (`read_rows`): a message
    /// steered into a running turn sits above Working. What the turn did
    /// before that message keeps its place above it, in a work row of its
    /// own (`arrange`), and every step keeps the place its time gives it, so
    /// the turn reads in the same order once it settles and history holds it.
    pub fn anchors(&self, rows: &[&Message]) -> Vec<usize> {
        let mut at = self.anchor(rows);
        let read = self.below_read(rows);
        let push_times: Vec<(usize, i64)> = if self.started_at_ms.is_some()
            && self.entries.iter().any(|e| e.started_at_ms.is_some())
        {
            rows.iter()
                .enumerate()
                .filter(|(_, r)| self.pushes(r))
                .filter_map(|(i, r)| written(r).map(|ms| (i, ms)))
                .collect()
        } else {
            Vec::new()
        };
        self.entries
            .iter()
            .map(|entry| {
                if self.started_at_ms.is_some()
                    && let Some(began) = entry.started_at_ms
                {
                    let earlier = push_times.iter().rev().find(|(_, ms)| *ms <= began).map(|(i, _)| *i);
                    at = at.max(earlier.map_or(0, |i| i + 1));
                }
                if working(entry)
                    && let Some(read) = read
                {
                    at = at.max(read);
                }
                at
            })
            .collect()
    }

    /// Just below the last shown row read into the turn; None where none
    /// was read (or none of them is shown).
    fn below_read(&self, rows: &[&Message]) -> Option<usize> {
        let read: HashSet<&str> = self.read_rows.iter().map(String::as_str).collect();
        rows.iter().rposition(|r| read.contains(r.id.as_str())).map(|i| i + 1)
    }

    /// A row that pushes the turn's place: not its own and filed by the Host.
    /// The turn's own answer that no item stands for (a backend whose live
    /// items carry no final message) pushes it too: the work goes above its
    /// answer. Local unfiled sends (`pending` or `sent_here`) carry the client
    /// clock and never push entries by timestamp comparison.
    fn pushes(&self, row: &Message) -> bool {
        if row.pending || row.sent_here || self.own_rows.contains(&row.id) {
            return false;
        }
        let traced = !self.turn_id.is_empty() && row.trace_id == self.turn_id;
        !traced || (row.role == "assistant" && row.phase == "final" && row.kind != "live")
    }
}

/// The turn's working line: its work row or Running box while the turn runs.
/// A work row of what the turn did before a message it read is not one
/// (its key names that message), and a step keeps the place its time gives
/// it, as it will in history.
pub(super) fn working(entry: &Entry) -> bool {
    entry.kind == Kind::Fold && !entry.key.contains(PART) && matches!(entry.status.as_str(), "running" | "pending" | crate::chat_view::STALLED)
}

/// Between a turn's fold key and the message a part of its work ran before:
/// `live:fold:<turn>@<row id>`.
pub const PART: char = '@';

/// A message read into a turn while it ran: the turn's work splits at it.
#[derive(Debug, Clone, PartialEq)]
pub struct Cut {
    /// Its `/log` row.
    pub row: String,
    /// When it was written (Host time).
    pub at_ms: i64,
}

/// A row's Host time; rows without one (unsent ones) never push the turn.
fn written(row: &Message) -> Option<i64> {
    crate::time_format::epoch_ms(&row.timestamp)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StatusLine {
    pub text: String,
    /// The agent is working (the interrupt key works).
    pub busy: bool,
    pub state: String,
}

pub(super) const TAIL_COLLAPSED: usize = 4;

pub(super) fn text<'a>(object: &'a Object, key: &str) -> &'a str {
    object.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(super) fn int(object: &Object, key: &str) -> Option<i64> {
    object.get(key).and_then(Value::as_i64)
}

pub(super) fn object<'a>(object: &'a Object, key: &str) -> Option<&'a Object> {
    object.get(key).and_then(Value::as_object)
}

/// `m:ss` (`h:mm:ss` past an hour).
pub fn clock(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    if seconds >= 3600 {
        format!("{}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

/// "12s", "1m 12s", "2h 3m", in the app's language.
pub fn worked(ms: i64) -> String {
    let tag = i18n::current();
    let n = |v: i64| format::number(tag, v);
    let seconds = (ms.max(0) + 500) / 1000;
    match seconds {
        s if s < 60 => format::span(tag, format::Span::Seconds, &n(s.max(1)), ""),
        s if s < 3600 => if s % 60 == 0 {
            format::span(tag, format::Span::Minutes, &n(s / 60), "")
        } else {
            format::span(tag, format::Span::MinutesSeconds, &n(s / 60), &n(s % 60))
        },
        s => format::span(tag, format::Span::HoursMinutes, &n(s / 3600), &n(s / 60 % 60)),
    }
}

/// A settled item's duration: "3.2s" under a minute, else "1m 12s".
pub(super) fn duration(ms: i64) -> String {
    if ms < 60_000 {
        let tag = i18n::current();
        format::span(tag, format::Span::Seconds, &format::decimal(tag, ms.max(0) as f64 / 1000.0, 1), "")
    } else {
        worked(ms)
    }
}

/// The one status line (§7.4), or none when idle.
pub fn status_line(view: &LiveView, host_now_ms: i64) -> Option<StatusLine> {
    let activity = view.activity();
    let state = text(activity, "state");
    let headline = text(activity, "headline");
    let since = |key: Option<i64>| key.map(|start| format!(" · {}", clock(host_now_ms - start))).unwrap_or_default();
    let turn_started = int(activity, "turn_started_ms");
    let (text, busy) = match state {
        "" | "idle" => return None,
        "tool" => {
            let tool = object(activity, "tool");
            let started = tool.and_then(|t| int(t, "started_at_ms"));
            let label = if headline.is_empty() { tool.map(|t| text(t, "label")).unwrap_or_default().to_owned() } else { headline.to_owned() };
            let more = int(activity, "running_tools").unwrap_or(0) - 1;
            let extra = if more > 0 { format!(" +{more}") } else { String::new() };
            (format!("● {label}{}{extra}", since(started)), true)
        }
        // i18n: chat, status line under a running turn: the agent is thinking (verb, ongoing); a timer may follow
        "thinking" => (format!("◌ {}{}", if headline.is_empty() { tr!("Thinking") } else { headline.to_owned() }, since(turn_started)), true),
        // i18n: chat, status line under a running turn: the agent is writing its reply (verb, ongoing); a timer may follow
        "responding" => (format!("◌ {}{}", tr!("Responding"), since(turn_started)), true),
        // i18n: chat, status line under a running turn: the agent is shortening its context (verb, ongoing); a timer may follow
        "compacting" => (format!("◌ {}{}", tr!("Compacting"), since(turn_started)), true),
        // Held for the machine: an ordinary working turn (no words of its own).
        // i18n: chat, status line under a running turn: the agent is working (verb, ongoing); a timer may follow
        "limited" if crate::chat_view::held_for_the_machine(activity) => (format!("◌ {}{}", tr!("Working"), since(turn_started)), true),
        "limited" => (format!("◌ {}", if headline.is_empty() { crate::chat_view::limited_words(activity) } else { headline.to_owned() }), true),
        // i18n: chat, status line: the agent is waiting for the user's answer
        "waiting" => (format!("◆ {}", if headline.is_empty() { tr!("Waiting for you") } else { headline.to_owned() }), false),
        // i18n: chat, status line: the turn was stopped before it finished (past participle)
        "interrupted" => (format!("■ {}", tr!("Interrupted")), false),
        // i18n: chat, status line: the agent keeps working on something in the background after its turn
        "background" => (format!("◇ {}", if headline.is_empty() { tr!("Working in the background") } else { headline.to_owned() }), false),
        // An unknown state is ignored.
        _ => return None,
    };
    Some(StatusLine { text, busy, state: state.to_owned() })
}

/// The ids durable rows carry: their own and their tools' and cells'.
struct Durable<'a> {
    by_row: HashMap<&'a str, &'a Message>,
    by_call: HashMap<&'a str, &'a str>,
}

fn durable_for<'a>(rows: &'a [Message], wanted_rows: &HashSet<&str>, wanted_calls: &HashSet<&str>) -> Durable<'a> {
    if wanted_rows.is_empty() && wanted_calls.is_empty() {
        return Durable { by_row: HashMap::new(), by_call: HashMap::new() };
    }
    let mut by_row = HashMap::with_capacity(wanted_rows.len());
    let mut by_call = HashMap::with_capacity(wanted_calls.len());
    let check_calls = !wanted_calls.is_empty();
    // Common streaming hot path: one wanted row and no tool call lookups.
    // Scan from the tail (where live turns land) with direct equality instead
    // of hashing 1,000 historical row ids.
    if !check_calls && wanted_rows.len() == 1 {
        let only = *wanted_rows.iter().next().expect("len == 1");
        if let Some(row) = rows
            .iter()
            .rev()
            .find(|m| m.id == only && m.kind != "live" && !m.pending && !m.activity)
        {
            by_row.insert(row.id.as_str(), row);
        }
        return Durable { by_row, by_call };
    }
    let single_row = (wanted_rows.len() == 1).then(|| *wanted_rows.iter().next().expect("len == 1"));
    let single_call = (wanted_calls.len() == 1).then(|| *wanted_calls.iter().next().expect("len == 1"));
    let wanted_rows_count = wanted_rows.len();
    let mut found_wanted = 0usize;
    for row in rows.iter().rev() {
        if row.kind == "live" || row.pending || row.activity || row.id.is_empty() {
            continue;
        }
        let row_id = row.id.as_str();
        let mut matched = false;
        if wanted_rows_count > 0
            && single_row.map_or_else(|| wanted_rows.contains(row_id), |only| row_id == only)
        {
            if let std::collections::hash_map::Entry::Vacant(slot) = by_row.entry(row_id) {
                slot.insert(row);
                found_wanted += 1;
            }
            matched = true;
        }
        if check_calls && (!row.tools.is_empty() || !row.display_cells.is_empty()) {
            for value in row.tools.iter().chain(&row.display_cells) {
                if let Some(id) = value.get("id").and_then(Value::as_str)
                    && single_call.map_or_else(|| wanted_calls.contains(id), |only| id == only)
                {
                    by_call.entry(id).or_insert(row_id);
                    if !matched {
                        by_row.entry(row_id).or_insert(row);
                        matched = true;
                    }
                }
            }
        }
        if found_wanted == wanted_rows_count && (!check_calls || by_call.len() == wanted_calls.len()) {
            break;
        }
    }
    Durable { by_row, by_call }
}

fn message_spoken(item: &Object) -> bool {
    item.get("spoken").and_then(Value::as_bool).unwrap_or(false)
        || crate::text::has_speech(text(item, "text"))
}

fn known_kind(kind: &str) -> bool {
    matches!(kind, "message" | "reasoning" | "tool" | "plan" | "diff" | "compaction")
}

pub(super) fn explore_category(item: &Object) -> Option<&str> {
    let tool = object(item, "tool")?;
    let category = text(tool, "category");
    (matches!(category, "read" | "list" | "search") && tool.get("group").and_then(Value::as_str).is_some_and(|g| !g.is_empty())).then_some(category)
}

/// The open turn's items as rows (§7.3, §7.5, §7.6).
pub fn present(view: &LiveView, rows: &[Message], options: &Options) -> Presented {
    let mut presented = Presented::default();
    let turn = view.turn();
    let Some(turn_id) = turn.map(|t| text(t, "turn_id").to_owned()).filter(|t| !t.is_empty()) else { return presented };
    let items: Vec<&Object> = view
        .items()
        .into_iter()
        .filter(|i| text(i, "turn_id") == turn_id && known_kind(text(i, "kind")))
        .filter(|i| !(options.veil && turn.is_some_and(|t| view.veiled(t, i))))
        .collect();
    let mut wanted_rows: HashSet<&str> = HashSet::new();
    let mut wanted_calls: HashSet<&str> = HashSet::new();
    for &item in &items {
        match text(item, "kind") {
            "message" => {
                let row_id = text(item, "row_id");
                if !row_id.is_empty() {
                    wanted_rows.insert(row_id);
                }
            }
            "tool" => {
                if let Some(call_id) = object(item, "tool").map(|t| text(t, "call_id")).filter(|c| !c.is_empty()) {
                    wanted_calls.insert(call_id);
                }
            }
            _ => {}
        }
    }
    let durable = durable_for(rows, &wanted_rows, &wanted_calls);
    let settled = turn.is_some_and(|t| !matches!(text(t, "status"), "running" | ""));
    // Taken over (§7.5): a durable row with the message's row_id, or a
    // tool or cell with the tool's call_id. A message (it never folds) is
    // shown by its row, in its place; everything else keeps its item row,
    // so a turn reads the same before and after it lands: one row per
    // tool, the reasoning, the fold.
    let owner_of = |item: &Object| -> Option<&str> {
        match text(item, "kind") {
            "message" => durable.by_row.get(text(item, "row_id")).map(|m| m.id.as_str()),
            "tool" => object(item, "tool").and_then(|t| durable.by_call.get(text(t, "call_id"))).copied(),
            _ => None,
        }
    };
    // Rows that carry a message: they show, at its place. Pre-grouped in O(I).
    let mut carried_by_row: HashMap<&str, Vec<&Object>> = HashMap::new();
    let mut message_rows: HashSet<&str> = HashSet::new();
    for &item in &items {
        if text(item, "kind") == "message" {
            let row_id = text(item, "row_id");
            if !row_id.is_empty() {
                message_rows.insert(row_id);
            }
            if let Some(row) = owner_of(item) {
                carried_by_row.entry(row).or_default().push(item);
            }
        }
    }
    let giving: HashSet<&str> = carried_by_row.keys().copied().collect();
    // The entry of the message chosen to stand for its row, as its item
    // says, except that a row the Host has made its turn's answer (`final`
    // and the turn's anchor, `session_rows`) is the answer: an item that
    // still says `commentary` (its promotion not yet here) does not fold it
    // away. Which item stands for the row is still the items' own choice
    // (the first live final, else the first). Only ever towards the answer,
    // and only for the anchor: a row `/log` merely calls final (text said
    // along the way, #827) or one that says commentary keeps the item's phase.
    let decided: HashSet<&str> = giving
        .iter()
        .copied()
        .filter(|&id| durable.by_row.get(id).is_some_and(|m| m.phase == "final" && m.session_rows.is_some()))
        .collect();
    let message_entry = |item: &Object| {
        let mut entry = item_entry(item, options);
        if owner_of(item).is_some_and(|row| decided.contains(row)) {
            entry.phase = "final".to_owned();
        }
        entry
    };
    let mut placed: HashSet<&str> = HashSet::new();
    let mut rows_of: HashMap<&str, Entry> = HashMap::new();
    let mut shown = Vec::with_capacity(items.len());
    let mut owned_seen: HashSet<&str> = HashSet::new();
    let mut owned_rows: Vec<&str> = Vec::new();
    for item in &items {
        let Some(row) = owner_of(item) else {
            shown.push(*item);
            continue;
        };
        presented.taken_over.insert(text(item, "id").to_owned(), row.to_owned());
        if owned_seen.insert(row) {
            owned_rows.push(row);
        }
        if let Some(tool) = object(item, "tool") {
            presented.stripped_calls.insert(text(tool, "call_id").to_owned());
        }
        if text(item, "kind") == "message"
            && let Some(carried) = carried_by_row.get(row)
        {
            // The row's text holds every message it carries: it shows once. Where it
            // holds the answer it stands in the answer's place (and keeps the answer's
            // row there when it lands): it is the answer, it never folds (#653);
            // otherwise in its first message's place, spoken when one of them was.
            let stands_for = carried
                .iter()
                .copied()
                .find(|other| text(other, "phase") != "commentary")
                .or_else(|| carried.first().copied());
            if stands_for.is_some_and(|chosen| text(chosen, "id") == text(item, "id")) && placed.insert(row) {
                let mut entry = message_entry(item);
                entry.row = row.to_owned();
                entry.spoken = entry.spoken || carried.iter().any(|other| message_spoken(other));
                rows_of.insert(text(item, "id"), entry);
                shown.push(*item);
            }
            continue;
        }
        shown.push(*item);
    }
    // A cell of the turn's own rows that groups tools the items show (an
    // exploration cell whose id joins its tools' call ids) is the fold's
    // work too: it is not shown again on its row beside the fold.
    let tool_calls: Vec<&str> = items.iter().filter_map(|i| object(i, "tool")).map(|t| text(t, "call_id")).filter(|c| !c.is_empty()).collect();
    if !tool_calls.is_empty() && !turn_id.is_empty() {
        let tool_call_set: HashSet<&str> = tool_calls.iter().copied().collect();
        for row in rows.iter().rev() {
            if row.display_cells.is_empty() || row.trace_id != turn_id {
                continue;
            }
            for cell in &row.display_cells {
                let id = cell.get("id").and_then(Value::as_str).unwrap_or_default();
                if !id.is_empty() && !tool_call_set.contains(id) && tool_calls.iter().any(|call| id.contains(call)) {
                    presented.stripped_calls.insert(id.to_owned());
                }
            }
        }
    }
    // A row whose every part an item row shows is not shown again.
    let calls: HashSet<&str> = items.iter().filter_map(|i| object(i, "tool")).map(|t| text(t, "call_id")).collect();
    for id in owned_rows.into_iter().filter(|r| !giving.contains(r)) {
        let Some(row) = durable.by_row.get(id).copied() else { continue };
        let carries_message = message_rows.contains(id);
        let every_call = row.tools.iter().chain(&row.display_cells).all(|v| v.get("id").and_then(Value::as_str).is_some_and(|c| calls.contains(c)));
        if every_call && (carries_message || row.display_text.trim().is_empty()) {
            presented.absorbed_rows.push(id.to_owned());
        }
    }
    // A live /log row an item shows (its row_id) is hidden.
    let claimed: HashSet<&str> = shown.iter().filter(|i| text(i, "kind") == "message").map(|i| text(i, "row_id")).filter(|r| !r.is_empty()).collect();
    if claimed.len() == 1 {
        let only = *claimed.iter().next().expect("len == 1");
        presented.hidden_rows = rows
            .iter()
            .filter(|m| m.kind == "live" && m.id == only)
            .map(|m| m.id.clone())
            .collect();
    } else if !claimed.is_empty() {
        presented.hidden_rows = rows.iter().filter(|m| m.kind == "live" && claimed.contains(m.id.as_str())).map(|m| m.id.clone()).collect();
    }

    let rows_of = rows_of.into_iter().map(|(id, entry)| (id.to_owned(), entry)).collect();
    // A settled turn's work row takes its time from the Host's /log summary
    // (the turn's last row) once it has landed (#653), and from the live
    // turn until then, so the row does not lose its time meanwhile.
    let live_turn = turn.expect("a turn");
    let summary = if settled { logged_summary(rows, &turn_id) } else { None };
    let read_rows: Vec<String> = live_turn
        .get("read_rows")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    // How each was read (`read_rows_at`, contract 195, one word per entry):
    // only a steer splits the work; one read at the turn's start belongs
    // with the turn's own message. An older Host sends no words: each splits.
    let read_at: Vec<String> = live_turn
        .get("read_rows_at")
        .and_then(Value::as_array)
        .map(|words| words.iter().map(|w| w.as_str().unwrap_or_default().to_owned()).collect())
        .unwrap_or_default();
    let steered: Vec<&String> = read_rows.iter().enumerate().filter(|(i, _)| read_at.get(*i).map(String::as_str) != Some("start")).map(|(_, id)| id).collect();
    // The work splits at each message steered into the turn, by when it was
    // written, as history splits it at that row (`history_fold`).
    let cuts: Vec<Cut> = if options.whole_turn || steered.is_empty() {
        Vec::new()
    } else {
        let mut cuts: Vec<Cut> = rows
            .iter()
            .filter(|r| steered.contains(&&r.id))
            .filter_map(|r| Some(Cut { row: r.id.clone(), at_ms: written(r)? }))
            .collect();
        cuts.sort_by_key(|c| c.at_ms);
        cuts
    };
    let began = |item: &Object| int(item, "started_at_ms");
    presented.entries = arrange_parts(&turn_id, summary.unwrap_or(live_turn), settled, &shown, &began, &cuts, rows_of, options).into_iter().flatten().collect();
    // A durable row whose commentary the work row folds is not shown in
    // the chat either; opened, it shows in its place again.
    let placed_rows: HashSet<&str> = presented.entries.iter().map(|e| e.row.as_str()).collect();
    let folded_rows: Vec<String> = giving.iter().filter(|r| !placed_rows.contains(*r)).map(|r| (*r).to_owned()).collect();
    presented.hidden_rows.extend(folded_rows);
    presented.turn_id = turn_id;
    presented.started_at_ms = turn.and_then(|t| int(t, "started_at_ms"));
    presented.read_rows = read_rows;
    presented.own_rows = presented.taken_over.values().chain(&presented.absorbed_rows).chain(&presented.hidden_rows).cloned().collect();
    presented
}


mod arrange;
mod entries;
#[cfg(test)]
mod tests;

pub use arrange::work_title;
pub(crate) use arrange::{arrange_parts, logged_summary};
pub use entries::refusal;
pub(crate) use entries::item_entry;
use entries::explore_entry;
