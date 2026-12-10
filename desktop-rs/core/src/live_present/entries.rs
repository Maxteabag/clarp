// i18n-screen: chat transcript (live work)

use std::collections::HashSet;

use serde_json::Value;

use crate::json::Object;
use crate::live::is_terminal;
use crate::tr;
use super::{Entry, Kind, Options, TAIL_COLLAPSED, clock, duration, explore_category, int, object, text, worked};

/// A tool row's title: what the tool did (or is doing) and its label
/// ("Ran cargo test", "Reading src/main.rs"); None for a category with no
/// words of its own.
fn verb(category: &str, status: &str, label: &str) -> Option<String> {
    let done = is_terminal(status);
    let stopped = status == "interrupted";
    // In every line below, {} is what the tool worked on (a command, a file path,
    // a search pattern, a URL or an agent's task), possibly empty.
    let text = match category {
        // i18n: chat, tool row title: a shell command that was stopped (past tense)
        "exec" if stopped => tr!("Stopped {}", label),
        // i18n: chat, tool row title: a shell command that ran (past tense)
        "exec" if done => tr!("Ran {}", label),
        // i18n: chat, tool row title: a shell command that is running now
        "exec" => tr!("Running {}", label),
        // i18n: chat, tool row title: a file the agent read (past tense)
        "read" if done => tr!("Read {}", label),
        // i18n: chat, tool row title: a file the agent is reading now
        "read" => tr!("Reading {}", label),
        // i18n: chat, tool row title: a folder the agent listed (past tense)
        "list" if done => tr!("Listed {}", label),
        // i18n: chat, tool row title: a folder the agent is listing now
        "list" => tr!("Listing {}", label),
        // i18n: chat, tool row title: what the agent searched for (past tense)
        "search" if done => tr!("Searched {}", label),
        // i18n: chat, tool row title: what the agent is searching for now
        "search" => tr!("Searching {}", label),
        // i18n: chat, tool row title: a file the agent edited (past tense)
        "edit" if done => tr!("Edited {}", label),
        // i18n: chat, tool row title: a file the agent is editing now
        "edit" => tr!("Editing {}", label),
        // i18n: chat, tool row title: a file the agent wrote (past tense)
        "write" if done => tr!("Wrote {}", label),
        // i18n: chat, tool row title: a file the agent is writing now
        "write" => tr!("Writing {}", label),
        // i18n: chat, tool row title: a web page the agent fetched (past tense)
        "fetch" if done => tr!("Fetched {}", label),
        // i18n: chat, tool row title: a web page the agent is fetching now
        "fetch" => tr!("Fetching {}", label),
        // i18n: chat, tool row title: the agent updated its to-do plan (past tense)
        "todo" if done => tr!("Updated the plan {}", label),
        // i18n: chat, tool row title: the agent is updating its to-do plan now
        "todo" => tr!("Updating the plan {}", label),
        // i18n: chat, tool row title: the agent handed a task to a helper agent (past tense)
        "agent" if done => tr!("Delegated {}", label),
        // i18n: chat, tool row title: the agent is handing a task to a helper agent now
        "agent" => tr!("Delegating {}", label),
        _ => return None,
    };
    Some(text.trim().to_owned())
}

fn elapsed_or_duration(item: &Object, options: &Options) -> String {
    let status = text(item, "status");
    let started = int(item, "started_at_ms").unwrap_or(0);
    match int(item, "ended_at_ms") {
        Some(ended) if is_terminal(status) => duration(ended - started),
        _ if status == "running" && started > 0 && options.host_now_ms > 0 => clock(options.host_now_ms - started),
        _ => String::new(),
    }
}

pub(super) fn join_meta(parts: &[String]) -> String {
    parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join(" · ")
}

pub(crate) fn item_entry(item: &Object, options: &Options) -> Entry {
    let id = text(item, "id");
    let key = format!("live:{id}");
    let status = text(item, "status").to_owned();
    let expanded = options.expanded.contains(&key);
    let mut entry = Entry {
        items: vec![id.to_owned()],
        status: status.clone(),
        rev: int(item, "rev").unwrap_or(0),
        started_at_ms: int(item, "started_at_ms"),
        expanded,
        key,
        ..Entry::default()
    };
    match text(item, "kind") {
        "message" => {
            entry.kind = Kind::Message;
            // As `/log` rows show it: no voice markup, while it streams no
            // tag that is still arriving, and the spoken gist apart (#823).
            let streaming = matches!(status.as_str(), "running" | "pending" | "");
            (entry.spoken_text, entry.text) = crate::text::reply_parts(text(item, "text"), streaming);
            entry.phase = text(item, "phase").to_owned();
            entry.spoken = item.get("spoken").and_then(Value::as_bool).unwrap_or(false)
                || crate::text::has_speech(text(item, "text"));
            if status == "interrupted" {
                // i18n: chat, small note beside a reply that was cut off when the turn was stopped (past participle)
                entry.meta = tr!("meta" => "interrupted");
            }
        }
        "reasoning" => {
            entry.kind = Kind::Reasoning;
            let title = text(item, "title");
            entry.title = match (is_terminal(&status), title.is_empty()) {
                (true, empty) => {
                    let took = worked(int(item, "ended_at_ms").unwrap_or(0) - int(item, "started_at_ms").unwrap_or(0));
                    if empty {
                        // i18n: chat, reasoning row title of a finished thought; {} is how long the agent thought ("12s")
                        tr!("Thought for {}", took)
                    } else {
                        // i18n: chat, reasoning row title of a finished thought; {0} is how long ("12s"), {1} the thought's own short title
                        tr!("Thought for {0}: {1}", took, title)
                    }
                }
                // i18n: chat, reasoning row title while the agent thinks (verb, ongoing)
                (false, true) => tr!("Thinking"),
                // i18n: chat, reasoning row title while the agent thinks; {} is the thought's own short title
                (false, false) => tr!("Thinking: {}", title), // ui-text: allow (the Host's short headline for the thought, not its text; desktop wording kept as it was)
            };
            let raw = text(item, "text");
            entry.expandable = !raw.trim().is_empty();
            if expanded {
                entry.lines = raw.lines().map(str::to_owned).collect();
            }
        }
        "tool" => tool_entry(item, options, &mut entry),
        "plan" => {
            entry.kind = Kind::Plan;
            let steps: Vec<&Object> = object(item, "plan").and_then(|p| p.get("steps")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).collect();
            let done = steps.iter().filter(|s| text(s, "status") == "completed").count();
            // i18n: chat, plan row title: progress of the agent's to-do plan; {0} steps finished, {1} steps in all
            entry.title = tr!("Plan · {0} of {1} done", done, steps.len());
            entry.lines = steps
                .iter()
                .map(|s| {
                    let mark = match text(s, "status") {
                        "completed" => "✓",
                        "in_progress" => "▸",
                        _ => "○",
                    };
                    format!("{mark} {}", text(s, "text"))
                })
                .collect();
        }
        "diff" => {
            entry.kind = Kind::Diff;
            let diff = object(item, "diff");
            let files: Vec<&Object> = diff.and_then(|d| d.get("files")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).collect();
            // i18n: chat, diff row title: how many files the turn changed; {n} is the count
            entry.title = tr!("Changed {n} file" | "Changed {n} files" % files.len());
            entry.meta = diff.map(diff_stats).unwrap_or_default();
            entry.expandable = true;
            if expanded {
                entry.lines = files.iter().map(|f| format!("{} {}", text(f, "path"), diff_stats(f))).collect();
                entry.lines.extend(diff.map(|d| text(d, "preview").lines().map(str::to_owned).collect::<Vec<_>>()).unwrap_or_default());
            }
        }
        _ => {
            entry.kind = Kind::Compaction;
            entry.title = if is_terminal(&status) {
                // i18n: chat, row title: the agent shortened its context (past tense)
                tr!("Compacted the context")
            } else {
                // i18n: chat, row title: the agent is shortening its context now
                tr!("Compacting the context")
            };
            entry.meta = elapsed_or_duration(item, options);
        }
    }
    entry
}

fn diff_stats(diff: &Object) -> String {
    format!("+{} −{}", int(diff, "added").unwrap_or(0), int(diff, "removed").unwrap_or(0))
}

fn tool_entry(item: &Object, options: &Options, entry: &mut Entry) {
    entry.kind = Kind::Tool;
    let empty = Object::new();
    let tool = object(item, "tool").unwrap_or(&empty);
    let status = entry.status.clone();
    let label = text(tool, "label");
    entry.title = verb(text(tool, "category"), &status, label)
        .unwrap_or_else(|| [text(tool, "name"), label].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" "));
    let output = object(tool, "output");
    // i18n: chat, small note on a tool row: the command's non-zero exit status; {} is the number
    let exit = output.and_then(|o| int(o, "exit_code")).filter(|c| *c != 0).map(|c| tr!("exit {}", c)).unwrap_or_default();
    let diff = object(tool, "diff").filter(|d| d.contains_key("added") || d.contains_key("removed"));
    // i18n: chat, small note on a tool row stopped with its turn (past participle)
    let stopped = if status == "interrupted" { tr!("meta" => "interrupted") } else { String::new() };
    entry.meta = match diff {
        Some(diff) => join_meta(&[diff_stats(diff), exit.clone(), stopped]),
        None if status == "interrupted" => stopped,
        None => join_meta(&[exit.clone(), elapsed_or_duration(item, options)]),
    };
    // Second line (§6): the explanation when explained, else with
    // explanations off the raw command.
    let explain = object(tool, "explain");
    if options.explanations {
        // A failed explanation (contract 55: with a `reason`) shows nothing.
        let state = explain.map(|e| text(e, "status")).unwrap_or_default();
        entry.secondary = explain.filter(|_| state != "failed").map(|e| text(e, "text")).unwrap_or_default().to_owned();
        // The line says Explaining… only while the Host has one pending;
        // none requested (null), failed or skipped shows nothing. A running
        // tool keeps the line so a late explanation lands without moving
        // the chat. A settled turn clears it (`present`).
        entry.explaining = entry.secondary.is_empty() && state == "pending";
        entry.reserve_secondary = entry.explaining || (!is_terminal(&status) && state != "failed");
    } else {
        entry.secondary = tool.get("command").and_then(Value::as_str).filter(|c| *c != label).unwrap_or_default().to_owned();
    }
    let tail: Vec<&str> = output
        .and_then(|o| o.get("tail"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // A tool the agent's runtime refused: its reason is one quiet line
    // under the title, in plain words; the output box stays folded.
    if let Some(reason) = refusal_from_lines(&tail) {
        entry.secondary = reason;
        entry.explaining = false;
        entry.reserve_secondary = false;
        entry.expandable = false;
        return;
    }
    let total = output.and_then(|o| int(o, "total_lines")).unwrap_or(tail.len() as i64).max(tail.len() as i64) as usize;
    let preview_raw = diff.map(|d| text(d, "preview")).unwrap_or_default();
    let has_preview = !preview_raw.is_empty();
    let command = tool.get("command").and_then(Value::as_str).filter(|command| !command.is_empty()).unwrap_or(label);
    let multiline_command = command.lines().nth(1).is_some();
    entry.expandable = multiline_command || !tail.is_empty() || has_preview;
    if entry.expanded {
        if has_preview {
            entry.lines = preview_raw.lines().map(str::to_owned).collect();
        } else {
            entry.lines = tail.iter().map(|s| (*s).to_owned()).collect();
            if total > tail.len() {
                // i18n: chat, opened tool output: how many earlier lines are not shown; {n} is the count
                entry.more = tr!("+{n} earlier line" | "+{n} earlier lines" % (total - tail.len()));
            }
        }
        if multiline_command {
            // The label is drawn in one line. Keep the original input in
            // the measured expanded body, separate from its output.
            let separator = (!entry.lines.is_empty()).then(String::new);
            entry.lines.splice(0..0, command.lines().map(str::to_owned).chain(separator));
        }
    } else if !tail.is_empty() && (status == "running" || status == "failed" || !exit.is_empty()) {
        // A running or failed command shows its last lines; a clean one folds.
        let start = tail.len().saturating_sub(TAIL_COLLAPSED);
        entry.lines = tail[start..].iter().map(|s| (*s).to_owned()).collect();
        if total > entry.lines.len() {
            // i18n: chat, folded tool output: how many more lines there are; {n} is the count
            entry.more = tr!("+{n} line" | "+{n} lines" % (total - entry.lines.len()));
        }
    }
}

/// Zero-allocation fast path for checking whether a tool's tail lines carry a
/// runtime refusal (`<tool_use_error>…`). Only joins lines when the first
/// non-blank line actually begins with `<tool_use_error>`.
pub(super) fn refusal_from_lines(lines: &[&str]) -> Option<String> {
    let first = lines.iter().find(|line| !line.trim().is_empty())?;
    if !first.trim_start().starts_with("<tool_use_error>") {
        return None;
    }
    refusal(&lines.join("\n"))
}

/// The reason a tool was refused, when `output` is the refusal the agent's
/// runtime writes in its tool result (`<tool_use_error>reason</tool_use_error>`):
/// the words inside, without the tags, on one line.
pub fn refusal(output: &str) -> Option<String> {
    let rest = output.trim().strip_prefix("<tool_use_error>")?;
    let inner = rest.trim_end().strip_suffix("</tool_use_error>").unwrap_or(rest);
    Some(inner.split_whitespace().collect::<Vec<_>>().join(" "))
}

pub(super) fn explore_entry(group: &str, members: &[&Object], options: &Options) -> Entry {
    // The Host's group ids read `explore:<first member>` already.
    let key = if group.starts_with("explore:") { format!("live:{group}") } else { format!("live:explore:{group}") };
    let expanded = options.expanded.contains(&key);
    let running = members.iter().any(|m| !is_terminal(text(m, "status")));
    let status = if running {
        "running"
    } else if members.iter().any(|m| text(m, "status") == "failed") {
        "failed"
    } else if members.iter().any(|m| text(m, "status") == "interrupted") {
        "interrupted"
    } else {
        "completed"
    };
    let count = |category: &str| {
        members
            .iter()
            .filter(|m| explore_category(m) == Some(category))
            .map(|m| object(m, "tool").map(|t| text(t, "label")).unwrap_or_default())
            .collect::<HashSet<_>>()
            .len()
    };
    let (files, searches, listings) = (count("read"), count("search"), count("list"));
    let mut parts: Vec<String> = Vec::new();
    if files > 0 {
        // i18n: chat, explore row title part: how many files the agent read; {n} is the count
        parts.push(tr!("{n} file" | "{n} files" % files));
    }
    if searches > 0 {
        // i18n: chat, explore row title part: how many searches the agent ran (noun); {n} is the count
        parts.push(tr!("{n} search" | "{n} searches" % searches));
    }
    if listings > 0 {
        // i18n: chat, explore row title part: how many folder listings the agent made (noun); {n} is the count
        parts.push(tr!("{n} listing" | "{n} listings" % listings));
    }
    let title = if running {
        // i18n: chat, explore row title while the agent reads and searches files (verb, ongoing)
        tr!("Exploring")
    } else {
        // i18n: separator between items of a short inline list ("2 files, 1 search"); keep the trailing space where the language uses one
        let separator = tr!("list separator" => ", ");
        // i18n: chat, explore row title of finished exploring; {} is a list such as "2 files, 1 search"
        tr!("Explored {}", parts.join(&separator))
    };
    Entry {
        key,
        kind: Kind::Explore,
        items: members.iter().map(|m| text(m, "id").to_owned()).collect(),
        status: status.to_owned(),
        title,
        lines: if expanded {
            members
                .iter()
                .map(|m| {
                    let tool = object(m, "tool");
                    let category = tool.map(|t| text(t, "category")).unwrap_or_default();
                    let label = tool.map(|t| text(t, "label")).unwrap_or_default();
                    verb(category, text(m, "status"), label).unwrap_or_else(|| label.to_owned())
                })
                .collect()
        } else {
            Vec::new()
        },
        expandable: true,
        expanded,
        rev: members.iter().map(|m| int(m, "rev").unwrap_or(0)).sum(),
        started_at_ms: members.iter().filter_map(|m| int(m, "started_at_ms")).min(),
        meta: if running { members.iter().filter_map(|m| int(m, "started_at_ms")).min().filter(|_| options.host_now_ms > 0).map(|s| clock(options.host_now_ms - s)).unwrap_or_default() } else { String::new() },
        ..Entry::default()
    }
}

