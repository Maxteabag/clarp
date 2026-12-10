//! Pure headless presenter for live turns, conversation history folds,
//! status lines, shimmer tones, and word-paced streaming reveal (`Pacer`).
//!
//! Depends only on [`crate::ports::LiveDataPort`] and `clarp-core` — zero
//! Slint, zero Tokio, zero `Engine` coupling.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};

use clarp_core::chat_view::{self, BoxLook};
use clarp_core::history_fold::{self, Folded, Piece};
use clarp_core::json::Object;
use clarp_core::live_present::{self, Entry, Kind, Options, Presented};
use clarp_core::presentation::{ALWAYS_VISIBLE, GROUPED, HIDE_WHEN_DONE};
use clarp_core::protocol::Message;

use crate::ports::LiveDataPort;

/// Maximum entries kept in [`Pacer`] so multi-day sessions do not accumulate
/// reveal state for every historical streamed message.
pub const MAX_PACER_ENTRIES: usize = 128;

/// Whether the chat's rows were read with coordination between agents veiled.
pub fn veils(port: &dyn LiveDataPort, session: &str) -> bool {
    port.conversation_coordination_hidden(session)
}

/// Whether the chat draws its Conversation view: the Host offers it, the
/// chat's choice says so, and the rows carry the Host's tags.
pub fn conversation_view(port: &dyn LiveDataPort, session: &str, rows: &[Message]) -> bool {
    port.chat_view_conversation(session) && chat_view::tagged(rows)
}

/// Whether Tool activity folds the running turn into its `Working` row.
pub fn folds_running(mode: i32) -> bool {
    mode == GROUPED || mode == HIDE_WHEN_DONE
}

/// The stalled turn's words (`stall::indicator`), when the Host offers Stop for it.
pub fn stall_words(port: &dyn LiveDataPort, session: &str, now_ms: i64) -> Option<String> {
    let agent = port.find_agent(session)?;
    let since = clarp_core::stall::stop_offered(agent)?;
    Some(clarp_core::stall::indicator(
        since,
        now_ms,
        agent.queued_turn_count > 0,
    ))
}

/// Whether the chat's Running box stands for its working indicator.
pub fn running_box_shown(port: &dyn LiveDataPort, session: &str) -> bool {
    port.find_agent(session).is_some_and(|a| a.busy)
        && port
            .conversation_rows(session)
            .is_some_and(|rows| conversation_view(port, session, rows))
}

#[allow(clippy::too_many_arguments)]
fn box_look(
    port: &dyn LiveDataPort,
    session: &str,
    rows: &[Message],
    trace: &str,
    audience: &str,
    activity: Option<&Object>,
    title: String,
    meta: String,
    other: Option<String>,
    now_ms: i64,
    stop_key: String,
) -> BoxLook {
    let agent = port.find_agent(session);
    let audience = if audience.trim().is_empty() {
        agent
            .map(|a| a.working_audience.as_str())
            .unwrap_or_default()
    } else {
        audience
    };
    let with = chat_view::between_agents(audience).then(|| {
        chat_view::working_with(&chat_view::sender_of(
            rows,
            trace,
            agent.map(|a| a.working_with.as_str()).unwrap_or_default(),
        ))
    });
    let step = activity.and_then(|a| {
        let text = |o: &Object, key: &str| {
            o.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        };
        let tool = a
            .get("tool")
            .and_then(|t| t.as_object())
            .map(|t| text(t, "name"))
            .unwrap_or_default();
        chat_view::step_words(&text(a, "state"), &tool)
    });
    BoxLook {
        title,
        meta,
        other,
        stall: stall_words(port, session, now_ms),
        stop_key,
        with,
        step,
    }
}

fn busy_box(
    port: &dyn LiveDataPort,
    session: &str,
    rows: &[Message],
    live: Option<&Presented>,
    now_ms: i64,
    stop_key: &str,
) -> Option<Presented> {
    let agent = port.find_agent(session)?;
    if !agent.busy {
        return None;
    }
    let stalled = stall_words(port, session, now_ms).is_some();
    let trace = match chat_view::busy_turn(rows) {
        Some(trace) => trace,
        None if stalled => String::new(),
        None => return None,
    };
    if !stalled && live.is_some_and(|l| !l.turn_id.is_empty() && l.turn_id == trace) {
        return None;
    }
    let clock = agent
        .turn_started_at
        .map(|at| live_present::clock(now_ms - at))
        .unwrap_or_default();
    let main_line = port.chat_main_turn_line(session);
    let key = if trace.is_empty() {
        "busy".to_owned()
    } else {
        trace.clone()
    };
    let look = box_look(
        port,
        session,
        rows,
        &trace,
        "",
        None,
        chat_view::running(""),
        clock,
        main_line,
        now_ms,
        stop_key.to_owned(),
    );
    let entries = chat_view::running_box(&[], &key, &look);
    Some(Presented {
        entries,
        turn_id: trace,
        ..Presented::default()
    })
}

/// Projects the chat's live entries over its `/log` rows (unpaced; callers apply
/// [`Pacer`] as needed).
#[allow(clippy::too_many_arguments)]
pub fn present_unpaced(
    port: &dyn LiveDataPort,
    session: &str,
    rows: &[Message],
    expanded: &HashSet<String>,
    now_ms: i64,
    stop_key: &str,
) -> Option<Presented> {
    let conversation = conversation_view(port, session, rows);
    if !port.live_active(session) {
        return conversation
            .then(|| busy_box(port, session, rows, None, now_ms, stop_key))
            .flatten();
    }
    let view = port.live_view(session)?;
    let host_now = view.host_now_ms(now_ms);
    let mode = port.chat_activity_mode(session);
    let options = Options {
        explanations: port.tool_explanations_enabled(session),
        expanded: expanded.clone(),
        host_now_ms: host_now,
        fold_running: conversation || folds_running(mode),
        hide_settled: !conversation && mode == HIDE_WHEN_DONE,
        show_commentary: !conversation && mode == ALWAYS_VISIBLE,
        veil: veils(port, session),
        whole_turn: conversation,
    };
    let mut presented = live_present::present(view, rows, &options);
    let running = view
        .turn()
        .is_some_and(|t| matches!(t.get("status").and_then(|s| s.as_str()), Some("running") | None));
    let main_line = port.chat_main_turn_line(session);
    if conversation {
        if running && !presented.turn_id.is_empty() {
            let started = view
                .turn()
                .and_then(|t| t.get("started_at_ms"))
                .and_then(|v| v.as_i64());
            let clock = started
                .map(|at| live_present::clock(host_now - at))
                .unwrap_or_default();
            let title = chat_view::running(&chat_view::status_words(view.activity()));
            let audience = view
                .turn()
                .and_then(|t| t.get("audience"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let look = box_look(
                port,
                session,
                rows,
                &presented.turn_id,
                &audience,
                Some(view.activity()),
                title,
                clock,
                main_line,
                now_ms,
                stop_key.to_owned(),
            );
            presented.entries =
                chat_view::running_box(&presented.entries, &presented.turn_id, &look);
        } else {
            let needs_row_check = presented.entries.iter().any(|e| !e.row.is_empty());
            if needs_row_check {
                let shown: HashSet<&str> = rows
                    .iter()
                    .filter(|r| chat_view::in_conversation(r))
                    .map(|r| r.id.as_str())
                    .collect();
                presented
                    .entries
                    .retain(|e| chat_view::finished_entry_stays(e, |row| shown.contains(row)));
            } else {
                presented
                    .entries
                    .retain(|e| chat_view::finished_entry_stays(e, |_| false));
            }
            if let Some(boxed) = busy_box(port, session, rows, Some(&presented), now_ms, stop_key) {
                presented.entries.extend(boxed.entries);
            }
        }
    } else if let Some(line) = main_line.filter(|_| running)
        && let Some(fold) = presented
            .entries
            .iter_mut()
            .find(|e| e.kind == Kind::Fold && e.status == "running")
    {
        fold.secondary = line;
    }
    Some(presented)
}

/// Projects finished turns folded over `/log` and retired live items.
pub fn history(
    port: &dyn LiveDataPort,
    session: &str,
    rows: &[Message],
    expanded: &HashSet<String>,
    live: Option<&Presented>,
) -> Folded {
    let view = port.live_view(session).filter(|_| port.live_active(session));
    let running = view
        .and_then(|v| v.turn())
        .is_some_and(|t| matches!(t.get("status").and_then(|s| s.as_str()), Some("running") | None));
    let busy = running || port.find_agent(session).is_some_and(|a| a.busy);
    let narrating = port.narrator_active();
    let explain = |tool: &Object| port.explanation_for(session, tool);
    let is_conversation = conversation_view(port, session, rows);
    let mut expanded = expanded.clone();
    if is_conversation {
        let opened: Vec<String> = expanded
            .iter()
            .filter_map(|k| k.strip_prefix(chat_view::WORK_PREFIX))
            .map(|t| format!("live:fold:{t}"))
            .collect();
        expanded.extend(opened);
    }
    let mode = port.chat_activity_mode(session);
    let options = history_fold::Options {
        summaries: port.log_turn_summary(),
        explanations: port.tool_explanations_enabled(session),
        expanded,
        open_turn: live.map(|l| l.turn_id.clone()).unwrap_or_default(),
        held_rows: live.map(|l| l.own_rows.clone()).unwrap_or_default(),
        busy,
        hide_settled: mode == HIDE_WHEN_DONE,
        show_commentary: mode == ALWAYS_VISIBLE,
        explain: narrating.then_some(&explain as &dyn Fn(&Object) -> String),
        veil: veils(port, session),
        whole_turn: is_conversation,
        read_into: port.read_into(),
    };
    let mut folded = history_fold::present(rows, view, &options);
    if is_conversation {
        conversation_history(&mut folded, &options.expanded);
    }
    folded
}

fn conversation_history(folded: &mut Folded, expanded: &HashSet<String>) {
    for fold in &mut folded.folds {
        let turn = chat_view::fold_turn(&fold.key);
        if !turn.is_empty() && expanded.contains(&chat_view::work_key(turn)) {
            continue;
        }
        fold.pieces.retain(|piece| match piece {
            Piece::Row(_) => true,
            Piece::Entry(entry) => entry.kind == Kind::Message && entry.phase != "commentary",
        });
    }
}

/// Projects the status line `(text, busy, interrupt_key)`.
pub fn status_line(
    port: &dyn LiveDataPort,
    session: &str,
    now_ms: i64,
    stop_key: &str,
) -> (String, bool, String) {
    let Some(view) = port.live_view(session).filter(|_| port.live_active(session)) else {
        return Default::default();
    };
    match live_present::status_line(view, view.host_now_ms(now_ms)) {
        Some(line) => (
            line.text,
            line.busy,
            if line.busy {
                stop_key.to_owned()
            } else {
                String::new()
            },
        ),
        None => Default::default(),
    }
}

/// Returns `true` when any shown item or status line ticks elapsed time.
pub fn ticking(port: &dyn LiveDataPort, session: &str) -> bool {
    if running_box_shown(port, session) {
        return true;
    }
    let Some(view) = port.live_view(session).filter(|_| port.live_active(session)) else {
        return false;
    };
    let busy = live_present::status_line(view, 0).is_some_and(|l| l.busy);
    busy || view
        .items()
        .iter()
        .any(|i| i.get("status").and_then(|s| s.as_str()) == Some("running"))
}

/// Deterministic content signature for diffing a live entry before touching UI models.
pub fn signature(entry: &Entry) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(
        32 + entry.status.len()
            + entry.title.len()
            + entry.meta.len()
            + entry.secondary.len()
            + entry.more.len()
            + entry.row.len()
            + entry.stop.len(),
    );
    let _ = write!(
        out,
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        entry.rev,
        entry.status,
        entry.title,
        entry.meta,
        entry.secondary,
        entry.expanded,
        entry.more,
        entry.lines.len(),
        entry.text.len(),
        entry.items.len(),
        entry.explaining,
        entry.row,
        entry.stop
    );
    out
}

/// The shimmer tone for a live row while active (`"accent"`, `"muted"`, or `""`).
pub fn shimmer(kind: Kind, status: &str) -> &'static str {
    if !matches!(status, "running" | "pending") {
        return "";
    }
    match kind {
        Kind::Tool | Kind::Explore | Kind::Plan | Kind::Diff | Kind::Fold => "accent",
        Kind::Reasoning | Kind::Compaction => "muted",
        Kind::Message => "",
    }
}

/// Computes `(low, high)` `#rrggbb` shimmer colours for `tone` in `theme`.
pub fn shimmer_colours(theme: &Object, tone: &str) -> Option<(String, String)> {
    let colour = |key: &str| {
        theme
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(clarp_core::reading_theme::rgb)
    };
    let (base, window, text) = (colour(tone)?, colour("window")?, colour("text")?);
    let mix = |a: (f64, f64, f64), b: (f64, f64, f64), f: f64| {
        let channel = |x: f64, y: f64| ((f * x + (1.0 - f) * y) * 255.0).round() as u8;
        format!(
            "#{:02x}{:02x}{:02x}",
            channel(a.0, b.0),
            channel(a.1, b.1),
            channel(a.2, b.2)
        )
    };
    Some((mix(base, window, 0.8), mix(base, text, 0.4)))
}

/// Paced word-step reveal of streaming messages, bounded to [`MAX_PACER_ENTRIES`].
#[derive(Default)]
pub struct Pacer {
    shown: HashMap<String, usize>,
    frames: HashMap<String, usize>,
    order: VecDeque<String>,
}

impl Pacer {
    fn touch_and_evict(&mut self, key: &str) {
        if !self.shown.contains_key(key) {
            self.order.push_back(key.to_owned());
            while self.shown.len() >= MAX_PACER_ENTRIES {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.shown.remove(&oldest);
                self.frames.remove(&oldest);
            }
        }
    }

    /// Returns the currently revealed slice of `text`.
    pub fn visible<'a>(&mut self, key: &str, text: &'a str, running: bool) -> &'a str {
        self.touch_and_evict(key);
        let shown = *self
            .shown
            .entry(key.to_owned())
            .or_insert(if running && text.len() < 400 { 0 } else { text.len() });
        let mut end = shown.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    }

    /// Advances every lagging message by one word step; returns `true` while any remain behind.
    pub fn advance(&mut self, texts: &[(String, usize, String)]) -> bool {
        let mut behind = false;
        for (key, _, text) in texts {
            self.touch_and_evict(key);
            let shown = self.shown.entry(key.clone()).or_insert(0);
            if *shown < text.len() {
                *shown = clarp_core::stream_text::next_reveal(*shown, text);
                *self.frames.entry(key.clone()).or_default() += 1;
                behind |= *shown < text.len();
            }
        }
        behind
    }

    pub fn frames(&self, key: &str) -> usize {
        self.frames.get(key).copied().unwrap_or(0)
    }

    pub fn behind(&self, key: &str, text: &str) -> bool {
        self.shown.get(key).is_some_and(|s| *s < text.len())
    }

    pub fn len(&self) -> usize {
        self.shown.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.shown.contains_key(key)
    }
}
