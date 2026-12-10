// i18n-screen: chat transcript (live work)

use std::collections::HashMap;

use crate::json::Object;
use crate::protocol::Message;
use crate::tr;
use super::{Cut, Entry, Kind, Options, PART, explore_category, explore_entry, int, item_entry, object, text, worked};

/// The Host's summary of turn `turn_id` (`log_turn_summary`): the `turn`
/// of its last `/log` row.
pub(crate) fn logged_summary<'a>(rows: &'a [Message], turn_id: &str) -> Option<&'a Object> {
    rows.iter().rev().filter(|m| !turn_id.is_empty() && m.trace_id == turn_id).find_map(|m| m.turn.as_ref())
}

/// The work row's title (#653, Arnie's ruling for every client): the count
/// is the calls the row folds (failed or killed ones keep their own rows
/// and are not counted), the time the /log summary's worked_ms.
/// "Worked for 11s · 3 tools", "Worked for 11s" with no folded call,
/// "3 tools" without a worked time, "Working · 2 tools" while it runs.
/// None: neither a worked time nor a folded call, so no work row.
pub fn work_title(running: bool, worked_ms: Option<i64>, calls: usize) -> Option<String> {
    // i18n: chat, work row of a turn: how many tool calls it folds; {n} is the count
    let count = (calls > 0).then(|| tr!("{n} tool" | "{n} tools" % calls));
    Some(match (running, worked_ms, count) {
        // i18n: chat, work row title while the turn runs; {} is the tool count ("3 tools")
        (true, _, Some(count)) => tr!("Working · {}", count),
        // i18n: chat, work row title while the turn runs (verb, ongoing)
        (true, _, None) => tr!("Working"),
        // i18n: chat, work row title of a finished turn; {0} is how long it worked ("11s"), {1} the tool count ("3 tools")
        (false, Some(ms), Some(count)) => tr!("Worked for {0} · {1}", worked(ms), count),
        // i18n: chat, work row title of a finished turn; {} is how long it worked ("11s")
        (false, Some(ms), None) => tr!("Worked for {}", worked(ms)),
        (false, None, Some(count)) => count,
        (false, None, None) => return None,
    })
}

/// A turn's item rows in parts, one more than `cuts`: what ran before the
/// first message read into the turn, between each two, and after the last
/// (#843). An item goes in the part its time (`at`) says; one without a time
/// stays in the part of the item before it. Each part folds on its own: the
/// last under the turn's key (`live:fold:<turn>`, Working while it runs),
/// each earlier one under the turn's key and the message it ran before
/// (`live:fold:<turn>@<row>`), counted only. Settled, the turn's worked time
/// goes on the last part that has a work row. The live turn and history's
/// settled turns (`history_fold`) read the same through this.
#[allow(clippy::too_many_arguments)]
pub(crate) fn arrange_parts(
    turn_id: &str,
    turn: &Object,
    settled: bool,
    shown: &[&Object],
    at: &dyn Fn(&Object) -> Option<i64>,
    cuts: &[Cut],
    mut rows_of: HashMap<String, Entry>,
    options: &Options,
) -> Vec<Vec<Entry>> {
    let mut parts: Vec<Vec<&Object>> = vec![Vec::new(); cuts.len() + 1];
    if cuts.is_empty() {
        parts[0].extend_from_slice(shown);
    } else {
        let mut part = 0;
        for &item in shown {
            if let Some(began) = at(item) {
                part = part.max(cuts.partition_point(|c| c.at_ms <= began));
            }
            parts[part].push(item);
        }
    }
    let last = cuts.len();
    let mut timed = true;
    let mut arranged: Vec<Vec<Entry>> = Vec::with_capacity(parts.len());
    for (index, items) in parts.iter().enumerate().rev() {
        let key = match cuts.get(index) {
            Some(cut) => format!("live:fold:{turn_id}{PART}{}", cut.row),
            None => format!("live:fold:{turn_id}"),
        };
        // The working line goes on below the last message read while the
        // turn runs, even before anything runs after it.
        let working = !settled && index == last && last > 0;
        let entries = arrange_part(&key, turn, settled, index == last, timed, working, items, &mut rows_of, options);
        timed &= !entries.iter().any(|e| e.kind == Kind::Fold);
        arranged.push(entries);
    }
    arranged.reverse();
    arranged
}

/// A turn's item rows as one part, never split (`arrange_parts` without a
/// message read into it). Older `history_fold` builds call it this way.
#[allow(dead_code)]
pub(crate) fn arrange(turn_id: &str, turn: &Object, settled: bool, shown: &[&Object], rows_of: HashMap<String, Entry>, options: &Options) -> Vec<Entry> {
    let began = |item: &Object| int(item, "started_at_ms");
    arrange_parts(turn_id, turn, settled, shown, &began, &[], rows_of, options).into_iter().flatten().collect()
}

/// One part of a turn's item rows: one entry per item (an entry in `rows_of`
/// stands for its item), consecutive explore members as one, and when the
/// turn has settled its work folded (§7.6) under `key`. `last`: the part
/// that runs now (a running turn's Working row); `timed`: the part that
/// shows the worked time; `working`: a Working row even with nothing folded.
#[allow(clippy::too_many_arguments)]
fn arrange_part(key: &str, turn: &Object, settled: bool, last: bool, timed: bool, working: bool, shown: &[&Object], rows_of: &mut HashMap<String, Entry>, options: &Options) -> Vec<Entry> {
    // One entry per item, consecutive explore members as one.
    let mut entries: Vec<Entry> = Vec::new();
    let mut index = 0;
    while index < shown.len() {
        let item = shown[index];
        if explore_category(item).is_some() {
            let group = object(item, "tool").map(|t| text(t, "group")).unwrap_or_default();
            let mut members = vec![item];
            while let Some(next) = shown.get(index + members.len()) {
                if explore_category(next).is_some() && object(next, "tool").map(|t| text(t, "group")) == Some(group) {
                    members.push(next);
                } else {
                    break;
                }
            }
            index += members.len();
            entries.push(explore_entry(group, &members, options));
            continue;
        }
        entries.push(rows_of.remove(text(item, "id")).unwrap_or_else(|| item_entry(item, options)));
        index += 1;
    }

    // A settled turn explains nothing more: no Explaining… and no line
    // held for one.
    if settled {
        for entry in entries.iter_mut().filter(|e| e.secondary.is_empty()) {
            entry.explaining = false;
            entry.reserve_secondary = false;
        }
    }

    // A settled turn folds its work (§7.6, Arnie's ruling for every client, #653): its
    // reasoning, its tools and the commentary between them, opened in place with the
    // rest. What failed or stopped stays in its row, and the answer never folds. A
    // commentary that carried speech (it held a <speak> block: the user heard it) stays
    // too, above the work row. The row counts the calls it opens to, never the
    // summary's tool count; with no time and no folded call there is no row. A running
    // turn folds the same way when the reader groups it: `Working · N tools`, the
    // calls so far. Always visible keeps commentary in its place.
    if settled || options.fold_running {
        let spoken = |entry: &Entry| entry.kind == Kind::Message && entry.spoken && entry.phase == "commentary";
        let stays = |entry: &Entry| {
            matches!(entry.status.as_str(), "failed" | "interrupted")
                || (settled && matches!(entry.status.as_str(), "running" | "pending"))
                || (entry.kind == Kind::Message && (entry.phase != "commentary" || entry.spoken || options.show_commentary))
        };
        let folded: Vec<usize> = (0..entries.len()).filter(|i| !stays(&entries[*i])).collect();
        let calls: usize = folded.iter().map(|&i| match entries[i].kind {
            Kind::Tool => 1,
            Kind::Explore => entries[i].items.len(),
            _ => 0,
        }).sum();
        let had_calls = entries.iter().any(|e| matches!(e.kind, Kind::Tool | Kind::Explore));
        let worked_ms = if settled && timed { int(turn, "worked_ms").or_else(|| Some(int(turn, "ended_at_ms")? - int(turn, "started_at_ms")?)) } else { None };
        // A row when there is folded work with a time or a call, or when every call
        // failed and the time is known; never for a turn that used nothing. A
        // running turn has one while it has folded work. What ran before a
        // message the running turn read is counted, not timed: it is not Working.
        let running = !settled && last;
        let has_work = !folded.is_empty() || (settled && had_calls) || (working && options.fold_running);
        if let Some(title) = work_title(running, worked_ms, calls).filter(|_| has_work) {
            let key = key.to_owned();
            let open = options.expanded.contains(&key) && !folded.is_empty() && !(settled && options.hide_settled);
            let started_at_ms = folded.iter().filter_map(|i| entries[*i].started_at_ms).min();
            // While it runs the row says for how long, as the explorer's
            // "working 15s" does, from the turn's start by the Host's clock.
            let meta = match (running, int(turn, "started_at_ms").or(started_at_ms)) {
                (true, Some(started)) if options.host_now_ms > 0 => crate::time_format::turn_elapsed(options.host_now_ms - started),
                _ => String::new(),
            };
            let fold = Entry {
                items: folded.iter().flat_map(|i| entries[*i].items.clone()).collect(),
                rev: folded.iter().map(|i| entries[*i].rev).sum(),
                started_at_ms,
                meta,
                key,
                kind: Kind::Fold,
                status: if settled { text(turn, "status").to_owned() } else if running { "running".to_owned() } else { "completed".to_owned() },
                title,
                expandable: !folded.is_empty(),
                expanded: open,
                ..Entry::default()
            };
            // Hide when done: a finished turn's work row goes, and what it
            // stood for with it.
            let shows_fold = !(settled && options.hide_settled);
            // Above the row: what came before the work and every spoken commentary.
            // Below it, in their places: what stays and, opened, the folded rows too.
            let first_work = folded.first().copied()
                .or_else(|| entries.iter().position(|e| matches!(e.kind, Kind::Tool | Kind::Explore)))
                .unwrap_or(entries.len());
            let mut is_folded = vec![false; entries.len()];
            for &i in &folded {
                is_folded[i] = true;
            }
            let mut kept: Vec<Entry> = Vec::with_capacity(entries.len() + 1);
            let mut below: Vec<Entry> = Vec::new();
            for (i, entry) in entries.into_iter().enumerate() {
                let folds = is_folded[i];
                if i < first_work || (!folds && spoken(&entry)) {
                    kept.push(entry);
                } else if open || !folds {
                    below.push(entry);
                }
            }
            if shows_fold {
                kept.push(fold);
            }
            kept.append(&mut below);
            entries = kept;
        }
    }
    entries
}

