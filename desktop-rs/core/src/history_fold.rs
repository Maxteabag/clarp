//! Finished turns in history (docs/live-items.md §7.6): each settled turn
//! of the `/log` rows folds behind `Worked for N · K tools` the way the
//! live fold does, with the same entries and keys, so a turn reads the same
//! while live items hold it, after the next turn takes over, and opened
//! cold. It needs the Host's turn summaries (`log_turn_summary`, §9): every
//! row of a turn carries its trace id, text rows their phase, and the last
//! row the turn's summary (worked time, tool count). A turn ended before the
//! Host had them folds without a worked time; none is guessed. Pure: the
//! window splices the pieces among the chat's rows.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

use crate::json::Object;
use crate::live::LiveView;
use crate::live_present::{self, Entry};
use crate::protocol::Message;

#[derive(Default)]
pub struct Options<'a> {
    /// The Host sends turn summaries in `/log` (`log_turn_summary`):
    /// without them history keeps its rows as they are.
    pub summaries: bool,
    /// The Host explains tool items (`tool_explanations.enabled`).
    pub explanations: bool,
    /// Entry keys the reader opened.
    pub expanded: HashSet<String>,
    /// The turn live items show and the rows they own: left to them.
    pub open_turn: String,
    pub held_rows: HashSet<String>,
    /// The agent works: the chat's last turn may not be over.
    pub busy: bool,
    /// Hide when done (#653): a settled turn's work row is left out; its
    /// rows fold as ever, so its tools do not show either.
    pub hide_settled: bool,
    /// Always visible: commentary stays in its place (#653).
    pub show_commentary: bool,
    /// The chat hides coordination between agents: a retired turn's items
    /// written for other agents are left out ([`LiveView::veiled`]).
    pub veil: bool,
    /// Conversation view: a turn's work stays one piece, never split at a
    /// message read into it (`live_present::Options::whole_turn`).
    pub whole_turn: bool,
    /// The Host names the turn a message was read into on its row (feature
    /// `read_into`, Rust Host contract 189): a turn splits exactly at its
    /// rows whose `read_into` is the turn's id, never by time alone.
    pub read_into: bool,
    /// A cached explanation of a `/log` tool call (never asks for one).
    pub explain: Option<&'a dyn Fn(&Object) -> String>,
}

/// One place in a folded turn: a durable row shown where it is, or an
/// entry (the fold, a tool) shown as a live row.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Piece {
    Row(String),
    Entry(Entry),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Fold {
    /// `live:fold:<turn id>`, as the live fold's.
    pub key: String,
    /// The prompt that started the turn and the row after the turn.
    pub prompt: Option<String>,
    pub next: Option<String>,
    pub pieces: Vec<Piece>,
}

#[derive(Debug, Clone, Default)]
pub struct Folded {
    pub folds: Vec<Fold>,
    /// Rows the folds stand for: not shown themselves.
    pub hidden_rows: HashSet<String>,
    /// Tool and cell ids entries show: left out of the rows that stay.
    pub stripped_calls: HashSet<String>,
    /// `/log` tool calls shown as rows without an explanation yet.
    pub unexplained: Vec<Object>,
    /// Rows the Host sent without their tool calls, in an open fold.
    pub details_wanted: Vec<String>,
}

/// Per-pass precomputed lookups shared across turns in `present`, eliminating
/// repeated O(N) scans and RFC3339 timestamp parses per turn.
struct Precomputed<'a> {
    row_ms: Vec<Option<i64>>,
    row_index_by_id: HashMap<&'a str, usize>,
    steered_by_turn: HashMap<&'a str, Vec<usize>>,
    user_timed: Vec<(usize, i64)>,
    live_options: live_present::Options,
}

/// The settled turns of `rows` as folds. A turn is the agent's rows after
/// a prompt (a user row) up to the next; it folds once it is over (a later
/// prompt, or the agent idle) and when it used a tool. The turn live items
/// show is theirs. A turn the live view retired folds from its items, so it
/// keeps its worked time, reasoning and keys; otherwise from `/log`. A user
/// row read into the turn (a message steered into it) splits it: the work
/// before it folds above it, the work after it below it, as the live turn
/// showed it (#843). A Host with `read_into` says which rows those are; an
/// older one leaves it to when they were written (#851).
pub fn present(rows: &[Message], live: Option<&LiveView>, options: &Options) -> Folded {
    let mut folded = Folded::default();
    let row_ms: Vec<Option<i64>> = rows.iter().map(ms).collect();
    let live_options = live_present::Options {
        explanations: options.explanations,
        expanded: options.expanded.clone(),
        host_now_ms: 0,
        fold_running: false,
        hide_settled: options.hide_settled,
        show_commentary: options.show_commentary,
        veil: options.veil,
        whole_turn: options.whole_turn,
    };
    if !options.summaries {
        retain_unfiled_messages(rows, &row_ms, live, options, &live_options, &mut folded);
        return folded;
    }
    // A message read into another turn (`read_into`) started none: it is
    // not a prompt, so the work after it stays its turn's, also where the
    // turn's own message had no trace to match its rows by.
    let prompts: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].role == "user" && !(options.read_into && !rows[i].read_into.is_empty())).collect();
    let mut prompt_by_trace: HashMap<&str, usize> = HashMap::with_capacity(prompts.len());
    for (slot, &p) in prompts.iter().enumerate() {
        let trace = rows[p].trace_id.as_str();
        if !trace.is_empty() {
            prompt_by_trace.entry(trace).or_insert(slot);
        }
    }
    let mut row_index_by_id: HashMap<&str, usize> = HashMap::with_capacity(rows.len());
    let mut steered_by_turn: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut user_timed: Vec<(usize, i64)> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if !row.id.is_empty() {
            row_index_by_id.entry(row.id.as_str()).or_insert(i);
        }
        if !options.whole_turn && row.role == "user" {
            if options.read_into {
                if !row.read_into.is_empty() && row.read_into_at != "start" && row_ms[i].is_some() {
                    steered_by_turn.entry(row.read_into.as_str()).or_default().push(i);
                }
            } else if !row.pending
                && let Some(t) = row_ms[i]
            {
                user_timed.push((i, t));
            }
        }
    }
    // Each agent row's turn: the prompt carrying its trace id, else the
    // last prompt written before it (the Host lands a turn's tool rows once
    // it is over, after a message sent meanwhile), else the one above it.
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); prompts.len() + 1];
    for (index, row) in rows.iter().enumerate() {
        // A note to the user (a tell-user line, kind `note`) is said to
        // them, not part of the turn's work: it never folds, and it is not
        // the turn's answer. Folding it as commentary hid it the moment the
        // turn counted as over, e.g. when the user sent the next message.
        if row.role == "user" || row.activity || row.kind == "note" {
            continue;
        }
        let traced = (!row.trace_id.is_empty()).then(|| prompt_by_trace.get(row.trace_id.as_str()).copied()).flatten();
        let timed = || {
            let at = row_ms[index]?;
            Some(prompts.iter().rposition(|&p| row_ms[p].is_some_and(|t| t <= at)))
        };
        let above = || prompts.partition_point(|&p| p < index).checked_sub(1);
        let turn = match traced {
            Some(turn) => Some(turn),
            None => timed().unwrap_or_else(above),
        };
        members[turn.map_or(0, |t| t + 1)].push(index);
    }
    let pre = Precomputed { row_ms, row_index_by_id, steered_by_turn, user_timed, live_options };
    for (slot, members) in members.into_iter().enumerate() {
        let prompt = slot.checked_sub(1).map(|t| prompts[t]);
        let next = prompts.get(slot).copied();
        let folds = turn(rows, prompt, &members, next, live, options, &pre, &mut folded);
        folded.folds.extend(folds);
    }
    retain_unfiled_messages(rows, &pre.row_ms, live, options, &pre.live_options, &mut folded);
    folded
}

/// The fold's rows in the fold's order, in the places they hold among the
/// chat's rows: `(places, rows)`, where the row now at `rows[i]` goes to
/// `places[i]` (both indexes into the chat's rows as they are). `None` when
/// they are in order already. The chat's own order can differ from the
/// Host's (a row inserted before one whose revision rose meanwhile); a
/// settled turn still reads as the Host wrote it, and no row moves past a
/// row of another turn.
pub fn turn_order(fold: &Fold, position: impl Fn(&str) -> Option<usize>) -> Option<(Vec<usize>, Vec<usize>)> {
    let rows: Vec<usize> = fold.pieces.iter().filter_map(|piece| match piece {
        Piece::Row(id) => position(id),
        Piece::Entry(_) => None,
    }).collect();
    let mut places = rows.clone();
    places.sort_unstable();
    (places != rows).then_some((places, rows))
}

/// A new live turn can arrive before the previous reply's /log delta. Keep
/// its already displayed completed messages until their exact durable ids
/// arrive; no transcript row is created or changed by this projection.
fn retain_unfiled_messages(
    rows: &[Message],
    row_ms: &[Option<i64>],
    live: Option<&LiveView>,
    options: &Options,
    live_options: &live_present::Options,
    folded: &mut Folded,
) {
    let Some(live) = live else { return };
    let mut retired = live.retired_turns().peekable();
    if retired.peek().is_none() {
        return;
    }
    let mut known: HashSet<&str> = HashSet::with_capacity(rows.len());
    let mut user_traces: HashSet<&str> = HashSet::new();
    let mut live_ids: HashSet<&str> = HashSet::new();
    for row in rows {
        if row.kind != "live" && !row.pending {
            known.insert(row.id.as_str());
        } else if row.kind == "live" {
            live_ids.insert(row.id.as_str());
        }
        if row.role == "user" && !row.trace_id.is_empty() {
            user_traces.insert(row.trace_id.as_str());
        }
    }
    for (turn, items) in retired {
        let trace = turn.get("turn_id").and_then(Value::as_str).unwrap_or_default();
        // A matching prompt admits this retained turn into this transcript.
        // A reset/new conversation must not revive a previous chat's reply.
        if trace.is_empty() || !user_traces.contains(trace) {
            continue;
        }
        let pieces: Vec<Piece> = items.iter().filter(|item| {
            let id = item.get("row_id").and_then(Value::as_str).unwrap_or_default();
            !(options.veil && live.veiled(turn, item))
                && item.get("kind").and_then(Value::as_str) == Some("message")
                && item.get("status").and_then(Value::as_str) == Some("completed")
                && item.get("phase").and_then(Value::as_str) == Some("final")
                && !id.is_empty() && !known.contains(id)
                && item.get("text").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
        }).map(|item| {
            // An older /log page may still carry the unfinished prefix under
            // this same id. The completed item owns that slot until finality
            // arrives, so hide the prefix rather than drawing a second reply.
            if let Some(id) = item.get("row_id").and_then(Value::as_str)
                && live_ids.contains(id) {
                folded.hidden_rows.insert(id.to_owned());
            }
            Piece::Entry(live_present::item_entry(item, live_options))
        }).collect();
        if pieces.is_empty() {
            continue;
        }
        // A final can begin after another prompt was sent while this turn
        // was working. Anchor the reply by its own time, not the turn
        // start, so retaining it does not move it above that prompt.
        let started = pieces.iter().filter_map(|piece| match piece {
            Piece::Entry(entry) => entry.started_at_ms,
            Piece::Row(_) => None,
        }).min().or_else(|| turn.get("started_at_ms").and_then(Value::as_i64));
        let next = rows.iter().enumerate().find(|(i, row)| row.role == "user" && row.trace_id != trace
            && started.is_some_and(|start| row_ms[*i].is_some_and(|time| time > start)));
        folded.folds.push(Fold {
            key: format!("live:handoff:{trace}"),
            // A final answer follows the turn's work, directly before its
            // next prompt; anchoring after the old prompt would move it up.
            prompt: None,
            next: next.map(|(_, row)| row.id.clone()),
            pieces,
        });
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A row's tool calls and cells with ids (provider sub-agent cells are
/// left to the row).
fn calls(row: &Message) -> impl Iterator<Item = (&Value, bool)> {
    let tools = row.tools.iter().map(|t| (t, false));
    let cells = row.display_cells.iter().filter(|c| text(c, "kind") != "subagents").map(|c| (c, true));
    tools.chain(cells).filter(|(v, _)| !text(v, "id").is_empty())
}

/// A tool's category from its name, or a Codex cell's from its kind.
fn category(name: &str) -> &'static str {
    match name {
        "Bash" | "BashOutput" | "shell" | "exec_command" | "command" | "local_shell" => "exec",
        "Read" | "NotebookRead" | "read" => "read",
        "Grep" | "Glob" | "search" => "search",
        "LS" | "list" => "list",
        "Edit" | "MultiEdit" | "NotebookEdit" | "apply_patch" | "patch" | "edit" => "edit",
        "Write" | "write" => "write",
        "WebFetch" | "WebSearch" | "web_search" | "fetch" => "fetch",
        "TodoWrite" | "update_plan" | "todo" => "todo",
        "Task" | "Agent" | "agent" => "agent",
        _ => "",
    }
}

/// `/log` status as an item's: a tool still running when its turn is over
/// was stopped.
fn status(value: &Value) -> &'static str {
    match text(value, "status") {
        "error" | "failed" | "killed" => "failed",
        "running" | "pending" => "interrupted",
        "interrupted" | "cancelled" => "interrupted",
        _ => "completed",
    }
}

/// A `/log` tool call or cell as a tool item.
fn tool_item(value: &Value, cell: bool, options: &Options) -> Object {
    let call = text(value, "id");
    let tool = if cell {
        let lines: Vec<&str> = value.get("lines").and_then(Value::as_array).into_iter().flatten().map(|l| text(l, "text")).filter(|t| !t.is_empty()).collect();
        let kind = text(value, "kind");
        json!({"name": text(value, "title"), "call_id": call, "category": category(kind), "label": text(value, "summary"),
            "output": {"tail": lines, "total_lines": lines.len()}})
    } else {
        let name = [text(value, "name"), text(value, "action")].into_iter().find(|s| !s.is_empty()).unwrap_or("Tool");
        let category = category(name);
        let command = text(value, "command");
        let path = text(value, "file_path");
        let label = match category {
            "exec" if !command.is_empty() => command,
            "read" | "edit" | "write" if !path.is_empty() => path,
            _ => [text(value, "summary"), text(value, "description"), command, path].into_iter().find(|s| !s.is_empty()).unwrap_or_default(),
        };
        let mut total_lines = 0usize;
        let mut tail: VecDeque<&str> = VecDeque::with_capacity(20);
        for line in text(value, "result").lines() {
            total_lines += 1;
            if tail.len() == 20 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        let mut tool = json!({"name": name, "call_id": call, "category": category, "label": label});
        if !command.is_empty() {
            tool["command"] = json!(command);
        }
        if total_lines > 0 {
            let tail: Vec<&str> = tail.into_iter().collect();
            tool["output"] = json!({"tail": tail, "total_lines": total_lines});
        }
        if let Some(explain) = options.explain.and_then(|explain| value.as_object().map(explain)).filter(|e| !e.is_empty()) {
            tool["explain"] = json!({"text": explain, "status": "ready"});
        }
        tool
    };
    json!({"id": format!("log:{call}"), "kind": "tool", "status": status(value), "tool": tool}).as_object().cloned().unwrap_or_default()
}

/// Whether a settled row's text reads before its tool calls. The one place
/// that decides it: a row the Host splits from a Claude turn holds the text
/// written first and the tool calls made after it, as the live turn draws
/// them, and the stored row says nothing else today, so text comes first.
/// Should rows come to say their order, this reads it.
pub fn text_before_tools(_row: &Message) -> bool {
    true
}

fn ms(row: &Message) -> Option<i64> {
    crate::time_format::epoch_ms(&row.timestamp)
}

#[allow(clippy::too_many_arguments)]
fn turn(
    rows: &[Message],
    prompt: Option<usize>,
    members: &[usize],
    next: Option<usize>,
    live: Option<&LiveView>,
    options: &Options,
    pre: &Precomputed<'_>,
    folded: &mut Folded,
) -> Vec<Fold> {
    if members.is_empty() {
        return Vec::new();
    }
    // In the order they were written (a row without a time keeps its place
    // after the one above it).
    let mut last = i64::MIN;
    let mut member_idx: Vec<(usize, i64)> = members
        .iter()
        .map(|&i| {
            last = pre.row_ms[i].unwrap_or(last);
            (i, last)
        })
        .collect();
    member_idx.sort_by_key(|&(_, time)| time);
    let members: Vec<(usize, &Message)> = member_idx.into_iter().map(|(i, _)| (i, &rows[i])).collect();
    // A streaming row: the turn is not over.
    if members.iter().any(|(_, m)| m.kind == "live" || m.pending) {
        return Vec::new();
    }
    let turn_id = prompt
        .map(|p| rows[p].trace_id.as_str())
        .filter(|t| !t.is_empty())
        .or_else(|| members.iter().map(|(_, m)| m.trace_id.as_str()).find(|t| !t.is_empty()))
        .unwrap_or_default();
    if (!turn_id.is_empty() && turn_id == options.open_turn) || members.iter().any(|(_, m)| options.held_rows.contains(&m.id)) {
        return Vec::new();
    }
    // The Host's summary of the turn, on its last row once it ended.
    let logged = members.iter().rev().find_map(|(_, m)| m.turn.as_ref());
    let over = logged.is_some() || next.is_some_and(|n| !rows[n].pending) || !options.busy;
    if !over {
        return Vec::new();
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut listed = 0usize;
    let mut unlisted = 0usize;
    for &(_, m) in &members {
        let mut row_calls = 0usize;
        for (v, _) in calls(m) {
            row_calls += 1;
            if seen.insert(text(v, "id")) {
                listed += 1;
            }
        }
        unlisted += (m.activity_count.max(0) as usize).saturating_sub(row_calls);
    }
    let tool_count = listed + unlisted;
    // What a turn wrote for other agents stays out of its fold in a chat
    // that hides them, as its rows do.
    let retired = (!turn_id.is_empty()).then(|| live.and_then(|v| v.retired(turn_id))).flatten().map(|(turn, items)| {
        let items: Vec<&Object> = items.into_iter().filter(|i| !(options.veil && live.is_some_and(|v| v.veiled(turn, i)))).collect();
        (turn, items)
    });
    // Plain text-only turns with no tool calls, no retired live state, and no
    // recorded worked duration can never emit a Fold entry; return before
    // constructing intermediate JSON items or scanning cuts.
    let has_logged_time = logged.is_some_and(|t| {
        t.get("worked_ms").and_then(Value::as_i64).is_some()
            || (t.get("ended_at_ms").and_then(Value::as_i64).is_some() && t.get("started_at_ms").and_then(Value::as_i64).is_some())
    });
    if tool_count == 0 && retired.is_none() && !has_logged_time {
        return Vec::new();
    }
    // Without a phase (an older row) the last text is the answer.
    let answer = members.iter().rposition(|(_, m)| !m.display_text.trim().is_empty());
    // Text written with its own tool calls, with more words after it in the
    // turn, was said along the way: the live turn shows it as commentary
    // the moment its tool begins. The Host's /log can still call it final (a
    // reply's own calls never mark it there), and taking that word made the
    // text fold while the turn was live and come back once history took the
    // turn over (#827).
    let along_the_way = |index: usize, row: &Message| calls(row).next().is_some() && answer.is_some_and(|a| a > index);
    let final_text = |index: usize, row: &Message| match row.phase.as_str() {
        "final" => !along_the_way(index, row),
        "commentary" => false,
        _ => answer == Some(index),
    };
    let remembered: HashMap<&str, &Object> = retired
        .iter()
        .flat_map(|(_, items)| items.iter())
        .filter_map(|i| Some((i.get("tool")?.get("call_id")?.as_str()?, *i)))
        .collect();
    let mut reasoning: Vec<&Object> = retired.iter().flat_map(|(_, items)| items.iter().copied()).filter(|i| i.get("kind").and_then(Value::as_str) == Some("reasoning")).collect();
    let ordinal = |i: &Object| i.get("ordinal").and_then(Value::as_i64).unwrap_or(0);

    // The turn's items in the order they were written: each row's text,
    // then its tool calls.
    let mut items: Vec<Object> = Vec::with_capacity(members.len() + listed);
    let mut rows_of: HashMap<String, Entry> = HashMap::new();
    let mut emitted: HashSet<&str> = HashSet::with_capacity(listed);
    let mut unexplained: Vec<(String, &Object)> = Vec::new();
    let live_options = &pre.live_options;
    let mut message = |items: &mut Vec<Object>, row: &Message, phase: &str| {
        // Durable rows are emitted back as `Piece::Row(row.id)`, so their
        // rendered text is never used by `arrange_parts`; avoid cloning
        // `row.text` and re-running `reply_parts` on every historical message.
        let id = format!("log:{}", row.id);
        let spoken = crate::text::has_speech(&row.text);
        if !row.id.is_empty() {
            let mut item = Object::with_capacity(4);
            item.insert("id".into(), Value::String(id.clone()));
            item.insert("kind".into(), Value::String("message".into()));
            item.insert("status".into(), Value::String("completed".into()));
            item.insert("phase".into(), Value::String(phase.to_owned()));
            let entry = Entry {
                key: format!("live:{id}"),
                kind: live_present::Kind::Message,
                items: vec![id.clone()],
                status: "completed".to_owned(),
                phase: phase.to_owned(),
                spoken,
                row: row.id.clone(),
                ..Entry::default()
            };
            rows_of.insert(id, entry);
            items.push(item);
        } else {
            let item = json!({"id": id, "kind": "message", "status": "completed", "phase": phase, "text": row.text, "row_id": row.id, "spoken": spoken});
            let item = item.as_object().cloned().unwrap_or_default();
            let entry = live_present::item_entry(&item, live_options);
            rows_of.insert(format!("log:{}", row.id), entry);
            items.push(item);
        }
    };
    let flush = |items: &mut Vec<Object>, reasoning: &mut Vec<&Object>, before: Option<i64>| {
        reasoning.retain(|r| {
            let due = before.is_none_or(|b| ordinal(r) < b);
            if due {
                items.push((*r).clone());
            }
            !due
        });
    };
    // A row's text: the answer (after any reasoning still due), else commentary.
    let mut text_of = |items: &mut Vec<Object>, reasoning: &mut Vec<&Object>, row: &Message, is_answer: bool| {
        if is_answer {
            flush(items, reasoning, None);
            message(items, row, "final");
        } else if !row.display_text.trim().is_empty() {
            message(items, row, "commentary");
        }
    };
    for (index, &(_, row)) in members.iter().enumerate() {
        let has_text = !row.display_text.trim().is_empty();
        let is_answer = has_text && final_text(index, row);
        let text_first = text_before_tools(row);
        if text_first {
            text_of(&mut items, &mut reasoning, row, is_answer);
        }
        for (value, cell) in calls(row) {
            let call = text(value, "id");
            if !emitted.insert(call) {
                continue;
            }
            folded.stripped_calls.insert(call.to_owned());
            match remembered.get(call) {
                Some(item) => {
                    flush(&mut items, &mut reasoning, Some(ordinal(item)));
                    items.push((*item).clone());
                }
                None => {
                    let item = tool_item(value, cell, options);
                    let explained = item.get("tool").and_then(|t| t.get("explain")).is_some();
                    if options.explanations && !cell && !explained && let Some(tool) = value.as_object() {
                        unexplained.push((format!("live:log:{call}"), tool));
                    }
                    items.push(item);
                }
            }
        }
        if !text_first {
            text_of(&mut items, &mut reasoning, row, is_answer);
        }
    }
    flush(&mut items, &mut reasoning, None);

    // The turn as the Host summed it up in /log (#653), else as the live
    // view saw it; without either, no worked time.
    let summary: Cow<'_, Object> = match logged.or(retired.map(|(turn, _)| turn)) {
        Some(turn) => Cow::Borrowed(turn),
        None => Cow::Owned(json!({"turn_id": turn_id, "status": "completed", "tool_count": tool_count}).as_object().cloned().unwrap_or_default()),
    };
    let id = if turn_id.is_empty() { format!("row:{}", members[0].1.id) } else { turn_id.to_owned() };
    let mut first: Option<i64> = None;
    let mut end: Option<i64> = None;
    for &(row_index, _) in &members {
        if let Some(t) = pre.row_ms[row_index] {
            first = Some(first.map_or(t, |f| f.min(t)));
            end = Some(end.map_or(t, |e| e.max(t)));
        }
    }
    // The work splits at each message read into the turn, as the live turn
    // split it at the rows it read (`live_present::arrange_parts`). A Host
    // with `read_into` names them: rows whose `read_into` is this turn's id
    // as the live view gives it (`turn_id`, `turn-<id>` for a message sent
    // without a trace, so never the prompt row's own empty trace). An older
    // Host: messages written while the turn worked, after its first row and
    // before its last.
    let cuts: Vec<live_present::Cut> = match (first, end) {
        _ if options.whole_turn => Vec::new(),
        _ if options.read_into => {
            if pre.steered_by_turn.is_empty() {
                Vec::new()
            } else {
                let ids: HashSet<&str> = logged
                    .and_then(|t| t.get("turn_id")).and_then(Value::as_str)
                    .into_iter()
                    .chain([turn_id])
                    .chain(members.iter().map(|(_, m)| m.trace_id.as_str()))
                    .filter(|t| !t.is_empty())
                    .collect();
                let mut matched: Vec<(usize, i64)> = Vec::new();
                for tid in ids {
                    if let Some(indices) = pre.steered_by_turn.get(tid) {
                        for &i in indices {
                            if Some(i) != prompt
                                && let Some(t) = pre.row_ms[i]
                            {
                                matched.push((i, t));
                            }
                        }
                    }
                }
                matched.sort_by_key(|&(i, t)| (t, i));
                matched.into_iter().map(|(i, at_ms)| live_present::Cut { row: rows[i].id.clone(), at_ms }).collect()
            }
        }
        (Some(first), Some(end)) => {
            let mut cuts: Vec<live_present::Cut> = pre
                .user_timed
                .iter()
                .filter(|&&(i, t)| Some(i) != prompt && t > first && t < end)
                .map(|&(i, at_ms)| live_present::Cut { row: rows[i].id.clone(), at_ms })
                .collect();
            cuts.sort_by_key(|c| c.at_ms);
            cuts
        }
        _ => Vec::new(),
    };
    // Only build the item-timestamp map when steered cuts actually split the turn.
    let mut when: HashMap<String, i64> = HashMap::new();
    if !cuts.is_empty() {
        let mut written = None;
        for &(row_index, row) in &members {
            written = pre.row_ms[row_index].or(written);
            let Some(at) = written else { continue };
            when.insert(format!("log:{}", row.id), at);
            for (value, _) in calls(row) {
                let call = text(value, "id");
                when.insert(format!("log:{call}"), at);
                when.insert(call.to_owned(), at);
            }
        }
    }
    let at = |item: &Object| {
        if cuts.is_empty() {
            return None;
        }
        let call = item.get("tool").and_then(|t| t.get("call_id")).and_then(Value::as_str).unwrap_or_default();
        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        when.get(id).or_else(|| when.get(call)).copied().or_else(|| item.get("started_at_ms").and_then(Value::as_i64))
    };
    let shown: Vec<&Object> = items.iter().collect();
    let parts = live_present::arrange_parts(&id, summary.as_ref(), true, &shown, &at, &cuts, rows_of, live_options);
    if tool_count == 0 && !parts.iter().flatten().any(|e| e.kind == live_present::Kind::Fold) {
        return Vec::new();
    }
    let opened = parts.iter().flatten().any(|e| e.kind == live_present::Kind::Fold && options.expanded.contains(&e.key));
    if opened || options.expanded.contains(&format!("live:fold:{id}")) {
        folded.details_wanted.extend(members.iter().filter(|(_, m)| m.tool_details_available).map(|(_, m)| m.id.clone()));
    }
    let position = |id: &str| pre.row_index_by_id.get(id).copied();
    let mut folds = Vec::new();
    for (index, entries) in parts.into_iter().enumerate() {
        if entries.is_empty() {
            continue;
        }
        // The first part goes after the turn's prompt, each later one after
        // the message it follows, before the next.
        let (part_prompt, part_next) = match index.checked_sub(1).map(|i| &cuts[i]) {
            None => (prompt.map(|p| rows[p].id.clone()), cuts.first().map(|c| c.row.clone()).or_else(|| next.map(|n| rows[n].id.clone()))),
            Some(cut) => {
                let after = cuts.get(index).map(|c| c.row.clone()).or_else(|| {
                    let from = position(&cut.row)?;
                    rows.iter().skip(from + 1).find(|r| r.role == "user").map(|r| r.id.clone())
                });
                (Some(cut.row.clone()), after)
            }
        };
        let key = match cuts.get(index) {
            Some(cut) => format!("live:fold:{id}{}{}", live_present::PART, cut.row),
            None => format!("live:fold:{id}"),
        };
        let pieces: Vec<Piece> = entries.into_iter().map(|e| if e.row.is_empty() { Piece::Entry(e) } else { Piece::Row(e.row) }).collect();
        folds.push(Fold { key, prompt: part_prompt, next: part_next, pieces });
    }
    // Only rows in view ask for an explanation.
    if !unexplained.is_empty() {
        let visible: HashSet<&str> = folds.iter().flat_map(|f| &f.pieces).filter_map(|p| if let Piece::Entry(e) = p { Some(e.key.as_str()) } else { None }).collect();
        folded.unexplained.extend(unexplained.into_iter().filter(|(key, _)| visible.contains(key.as_str())).map(|(_, tool)| tool.clone()));
    }
    let placed: HashSet<&str> = folds.iter().flat_map(|f| &f.pieces).filter_map(|p| if let Piece::Row(id) = p { Some(id.as_str()) } else { None }).collect();
    for &(_, row) in &members {
        let shown_here = !row.display_text.trim().is_empty() || calls(row).next().is_some();
        if shown_here && !placed.contains(row.id.as_str()) {
            folded.hidden_rows.insert(row.id.clone());
        }
    }
    folds
}
