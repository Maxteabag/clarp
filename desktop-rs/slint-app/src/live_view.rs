//! Live items in a pane (docs/live-items.md §7): the open turn's entries
//! (`clarp_core::live_present`) as transcript rows, the status line, and the
//! clock that ticks running items' elapsed times from the Host's clock.

use std::collections::HashSet;
use std::time::Duration;

use clarp_core::live_present::{Entry, Kind, Options, Presented};
use clarp_core::protocol::Message;
use clarp_engine::Engine;
use slint::{ModelRc, SharedString, VecModel};

use crate::{LiveRow, MessageRow};

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Whether the Host explains tool items (its setting, as `GET /live` and
/// the snapshot say; on by default).
pub(crate) fn explanations(engine: &Engine, session: &str) -> bool {
    engine.tool_explanations_enabled(session)
}

/// The chat's live entries over its `/log` rows, or none without live items.
/// In Conversation view (`chat_view`, #702) a running turn is one Running
/// box and a finished one only its reply; with no live turn to say so, a
/// working agent still gets the box.
pub(crate) fn present(engine: &Engine, session: &str, rows: &[Message], expanded: &HashSet<String>) -> Option<Presented> {
    let conversation = conversation_view(engine, session, rows);
    if !engine.live_active(session) {
        return conversation.then(|| busy_box(engine, session, rows, None)).flatten();
    }
    let view = engine.live_view(session)?;
    let host_now = view.host_now_ms(now_ms());
    let options = Options {
        explanations: explanations(engine, session),
        expanded: expanded.clone(),
        host_now_ms: host_now,
        fold_running: conversation || folds_running(engine.chat_activity_mode(session)),
        hide_settled: !conversation && engine.chat_activity_mode(session) == clarp_core::presentation::HIDE_WHEN_DONE,
        show_commentary: !conversation && engine.chat_activity_mode(session) == clarp_core::presentation::ALWAYS_VISIBLE,
        veil: veils(engine, session),
        whole_turn: conversation,
    };
    let mut presented = clarp_core::live_present::present(view, rows, &options);
    let running = view.turn().is_some_and(|t| matches!(t.get("status").and_then(|s| s.as_str()), Some("running") | None));
    let main_line = engine.chat_main_turn_line(session);
    if conversation {
        if running && !presented.turn_id.is_empty() {
            let started = view.turn().and_then(|t| t.get("started_at_ms")).and_then(|v| v.as_i64());
            let clock = started.map(|at| clarp_core::live_present::clock(host_now - at)).unwrap_or_default();
            let title = clarp_core::chat_view::running(&clarp_core::chat_view::status_words(view.activity()));
            let audience = view.turn().and_then(|t| t.get("audience")).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
            let look = box_look(engine, session, rows, &presented.turn_id, &audience, Some(view.activity()), title, clock, main_line);
            presented.entries = clarp_core::chat_view::running_box(&presented.entries, &presented.turn_id, &look);
        } else {
            let shown: HashSet<&str> = rows.iter().filter(|r| clarp_core::chat_view::in_conversation(r)).map(|r| r.id.as_str()).collect();
            presented.entries.retain(|e| clarp_core::chat_view::finished_entry_stays(e, |row| shown.contains(row)));
            if let Some(boxed) = busy_box(engine, session, rows, Some(&presented)) {
                presented.entries.extend(boxed.entries);
            }
        }
    } else if let Some(line) = main_line.filter(|_| running) {
        // The fork's turn is what the user talks to; the agent's own turn
        // is a quiet line on its working row (iOS: inside its indicator).
        if let Some(fold) = presented.entries.iter_mut().find(|e| e.kind == Kind::Fold && e.status == "running") {
            fold.secondary = line;
        }
    }
    pace(&mut presented);
    Some(presented)
}

/// Whether the chat's rows were read with coordination between agents left
/// out (`hidden_coordination`'s echo): its live items leave out what a turn
/// wrote for other agents the same way (docs/protocol.md "Live rows follow
/// the same rule"). A visit that shows them reads them shown.
pub(crate) fn veils(engine: &Engine, session: &str) -> bool {
    engine.conversation(session).and_then(|c| c.coordination()).and_then(|e| e.get("hidden")).and_then(|h| h.as_bool()).unwrap_or(false)
}

/// Whether the chat draws its Conversation view: the Host offers it, the
/// chat's choice says so and the rows carry the Host's tags.
pub(crate) fn conversation_view(engine: &Engine, session: &str, rows: &[Message]) -> bool {
    engine.chat_view_conversation(session) && clarp_core::chat_view::tagged(rows)
}

/// The Running box of a working agent no live turn tells of (live items
/// off, or between its turns): after the chat's newest rows, "Running…"
/// with its clock from the snapshot. None while idle, or once the newest
/// prompt's turn has its anchor.
fn busy_box(engine: &Engine, session: &str, rows: &[Message], live: Option<&Presented>) -> Option<Presented> {
    let agent = engine.roster().find(session)?;
    if !agent.busy {
        return None;
    }
    // A stalled agent always has its box: it is never hidden (#249).
    let stalled = stall_words(engine, session).is_some();
    let trace = match clarp_core::chat_view::busy_turn(rows) {
        Some(trace) => trace,
        None if stalled => String::new(),
        None => return None,
    };
    if !stalled && live.is_some_and(|l| !l.turn_id.is_empty() && l.turn_id == trace) {
        return None;
    }
    let clock = agent.turn_started_at.map(|at| clarp_core::live_present::clock(now_ms() - at)).unwrap_or_default();
    let main_line = engine.chat_main_turn_line(session);
    let key = if trace.is_empty() { "busy".to_owned() } else { trace.clone() };
    let look = box_look(engine, session, rows, &trace, "", None, clarp_core::chat_view::running(""), clock, main_line);
    let entries = clarp_core::chat_view::running_box(&[], &key, &look);
    Some(Presented { entries, turn_id: trace, ..Presented::default() })
}

/// What the Running box says: what runs, its clock and the fork's line;
/// for a turn another agent started (the live turn's `audience`, else the
/// agent row's), "Working with <Name>" and the kind of step only; for a
/// stalled turn (#249) the working indicator's own words, with Stop.
#[allow(clippy::too_many_arguments)]
fn box_look(
    engine: &Engine,
    session: &str,
    rows: &[Message],
    trace: &str,
    audience: &str,
    activity: Option<&clarp_core::json::Object>,
    title: String,
    meta: String,
    other: Option<String>,
) -> clarp_core::chat_view::BoxLook {
    use clarp_core::chat_view;
    let agent = engine.roster().find(session);
    let audience = if audience.trim().is_empty() { agent.map(|a| a.working_audience.as_str()).unwrap_or_default() } else { audience };
    let with = chat_view::between_agents(audience).then(|| chat_view::working_with(&chat_view::sender_of(rows, trace, agent.map(|a| a.working_with.as_str()).unwrap_or_default())));
    let step = activity.and_then(|a| {
        let text = |o: &clarp_core::json::Object, key: &str| o.get(key).and_then(|v| v.as_str()).unwrap_or_default().trim().to_ascii_lowercase();
        let tool = a.get("tool").and_then(|t| t.as_object()).map(|t| text(t, "name")).unwrap_or_default();
        chat_view::step_words(&text(a, "state"), &tool)
    });
    chat_view::BoxLook {
        title,
        meta,
        other,
        stall: stall_words(engine, session),
        stop_key: stop_key(engine),
        with,
        step,
    }
}

/// The stalled turn's words (`stall::indicator`), when the Host offers
/// Stop for it; None otherwise.
pub(crate) fn stall_words(engine: &Engine, session: &str) -> Option<String> {
    let agent = engine.roster().find(session)?;
    let since = clarp_core::stall::stop_offered(agent)?;
    Some(clarp_core::stall::indicator(since, now_ms(), agent.queued_turn_count > 0))
}

/// Whether the chat's Running box stands for its working indicator: the
/// chat draws its Conversation view and its agent works. The pane then
/// leaves out its own stalled line, which the box carries.
pub(crate) fn running_box_shown(engine: &Engine, session: &str) -> bool {
    engine.roster().find(session).is_some_and(|a| a.busy)
        && engine.conversation(session).is_some_and(|c| conversation_view(engine, session, c.rows()))
}

/// Whether Tool activity folds the running turn into its `Working` row:
/// Grouped and Hide when done do (#653); Always visible and Group old show
/// the running turn's rows as they come.
pub(crate) fn folds_running(mode: i32) -> bool {
    use clarp_core::presentation::{GROUPED, HIDE_WHEN_DONE};
    mode == GROUPED || mode == HIDE_WHEN_DONE
}

/// The chat's finished turns folded (`clarp_core::history_fold`): every
/// settled turn but the one live items show, from its retired live items
/// when the view kept them, else from `/log`.
pub(crate) fn history(engine: &Engine, session: &str, rows: &[Message], expanded: &HashSet<String>, live: Option<&Presented>) -> clarp_core::history_fold::Folded {
    let view = engine.live_view(session).filter(|_| engine.live_active(session));
    let running = view.and_then(|v| v.turn()).is_some_and(|t| matches!(t.get("status").and_then(|s| s.as_str()), Some("running") | None));
    let busy = running || engine.roster().find(session).is_some_and(|a| a.busy);
    let narrating = engine.narrator_enabled() && !engine.narrator_unavailable();
    let explain = |tool: &clarp_core::json::Object| engine.explanation_for(session, tool);
    // Conversation view (#727): an opened turn's work lists its steps at
    // once, inside its box, as on iOS: its work row opens with it.
    let mut expanded = expanded.clone();
    if conversation_view(engine, session, rows) {
        let opened: Vec<String> = expanded.iter().filter_map(|k| k.strip_prefix(clarp_core::chat_view::WORK_PREFIX)).map(|t| format!("live:fold:{t}")).collect();
        expanded.extend(opened);
    }
    let options = clarp_core::history_fold::Options {
        summaries: engine.log_turn_summary(),
        explanations: explanations(engine, session),
        expanded: expanded.clone(),
        open_turn: live.map(|l| l.turn_id.clone()).unwrap_or_default(),
        held_rows: live.map(|l| l.own_rows.clone()).unwrap_or_default(),
        busy,
        hide_settled: engine.chat_activity_mode(session) == clarp_core::presentation::HIDE_WHEN_DONE,
        show_commentary: engine.chat_activity_mode(session) == clarp_core::presentation::ALWAYS_VISIBLE,
        explain: narrating.then_some(&explain as &dyn Fn(&clarp_core::json::Object) -> String),
        veil: veils(engine, session),
        whole_turn: conversation_view(engine, session, rows),
        read_into: engine.read_into(),
    };
    let mut folded = clarp_core::history_fold::present(rows, view, &options);
    if conversation_view(engine, session, rows) {
        conversation_history(&mut folded, &expanded);
    }
    folded
}

/// Finished turns in Conversation view: a turn's work row and its steps
/// leave with its rows; its reply stays. A turn opened with Show work
/// reads as the Session view draws it.
fn conversation_history(folded: &mut clarp_core::history_fold::Folded, expanded: &HashSet<String>) {
    use clarp_core::history_fold::Piece;
    for fold in &mut folded.folds {
        let turn = clarp_core::chat_view::fold_turn(&fold.key);
        if !turn.is_empty() && expanded.contains(&clarp_core::chat_view::work_key(turn)) {
            continue;
        }
        fold.pieces.retain(|piece| match piece {
            Piece::Row(_) => true,
            Piece::Entry(entry) => entry.kind == Kind::Message && entry.phase != "commentary",
        });
    }
}

/// The status line: its text, whether the agent works, the interrupt key.
pub(crate) fn status(engine: &Engine, session: &str) -> (String, bool, String) {
    status_with_stop_key(engine, session, None)
}

/// Like [`status`], reusing a pre-resolved stop-agent key label so multi-pane
/// 30 Hz `tick_live` passes never re-parse keymap overrides per pane.
pub(crate) fn status_with_stop_key(engine: &Engine, session: &str, stop: Option<&str>) -> (String, bool, String) {
    let Some(view) = engine.live_view(session).filter(|_| engine.live_active(session)) else { return Default::default() };
    match clarp_core::live_present::status_line(view, view.host_now_ms(now_ms())) {
        Some(line) => (
            line.text,
            line.busy,
            if line.busy {
                stop.map_or_else(|| stop_key(engine), str::to_owned)
            } else {
                String::new()
            },
        ),
        None => Default::default(),
    }
}

/// The key that interrupts the agent, as the user's keymap has it (Ctrl+.
/// by default).
pub(crate) fn stop_key(engine: &Engine) -> String {
    crate::keymap::shown("composer", "stop-agent", &crate::commands::overrides_of(engine)).unwrap_or_default()
}

/// Whether anything shown ticks (a running item, a busy status line).
pub(crate) fn ticking(engine: &Engine, session: &str) -> bool {
    // The Running box's clock and a stall's minutes move while it shows.
    if running_box_shown(engine, session) {
        return true;
    }
    let Some(view) = engine.live_view(session).filter(|_| engine.live_active(session)) else { return false };
    let busy = clarp_core::live_present::status_line(view, 0).is_some_and(|l| l.busy);
    busy || view.items().iter().any(|i| i.get("status").and_then(|s| s.as_str()) == Some("running"))
}

/// What a live row is built from: an equal signature builds an equal row.
pub(crate) fn signature(entry: &Entry) -> String {
    format!(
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
    )
}

/// The tone a live row's label shimmers in while it works: "accent" for
/// what acts (a tool, an explore group, a plan, a diff), "muted" for what
/// thinks (reasoning, compaction), "" once it settles. A streaming reply
/// shows its text growing: it never shimmers. The work row shimmers while
/// its turn runs (`Working · 2 tools`) like the tools it stands for.
pub(crate) fn shimmer(kind: Kind, status: &str) -> &'static str {
    if !matches!(status, "running" | "pending") {
        return "";
    }
    match kind {
        Kind::Tool | Kind::Explore | Kind::Plan | Kind::Diff | Kind::Fold => "accent",
        Kind::Reasoning | Kind::Compaction => "muted",
        Kind::Message => "",
    }
}

/// A theme's shimmer colours for `tone` (its key: "accent", "mutedText"),
/// as (low, high) `#rrggbb`: the letters rest at 80% of the tone over the
/// window, and the glow brings them 60% of the way to the body text. Both
/// ends stay readable on every theme, and on Hacker, where the accent is
/// as bright as the text, the dimmer rest still lets the glow show.
pub(crate) fn shimmer_colours(theme: &clarp_core::json::Object, tone: &str) -> Option<(String, String)> {
    let colour = |key: &str| theme.get(key).and_then(|v| v.as_str()).and_then(clarp_core::reading_theme::rgb);
    let (base, window, text) = (colour(tone)?, colour("window")?, colour("text")?);
    let mix = |a: (f64, f64, f64), b: (f64, f64, f64), f: f64| {
        let channel = |x: f64, y: f64| ((f * x + (1.0 - f) * y) * 255.0).round() as u8;
        format!("#{:02x}{:02x}{:02x}", channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
    };
    Some((mix(base, window, 0.8), mix(base, text, 0.4)))
}

pub(crate) fn row(entry: &Entry, blocks: Vec<crate::MessageBlock>) -> MessageRow {
    let message = entry.kind == Kind::Message;
    let tone = shimmer(entry.kind, &entry.status);
    // The label and the line under it are one line each in a box of a
    // line's height: a multi-line command (a heredoc) would draw its other
    // lines over the rows around it.
    let title = crate::view::one_line(&entry.title);
    let secondary = crate::view::one_line(&entry.secondary);
    let letters: Vec<SharedString> = if tone.is_empty() {
        Vec::new()
    } else {
        let mut buf = [0u8; 4];
        title.chars().map(|c| SharedString::from(&*c.encode_utf8(&mut buf))).collect()
    };
    let has_rich_text = blocks.iter().any(|b| matches!(b.kind.as_str(), "prose" | "heading" | "quote") && !b.plain);
    let can_open_panel = message && (blocks.len() > 1 || blocks.iter().any(|b| matches!(b.kind.as_str(), "code" | "table")));
    let blocks = crate::view::coalesce_plain_prose(blocks);
    MessageRow {
        id: entry.key.clone().into(),
        author: if message { "assistant" } else { "live" }.into(),
        spoken: entry.spoken_text.clone().into(),
        blocks: if blocks.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(blocks)) },
        has_rich_text,
        can_open_panel,
        stamp: SharedString::new(),
        meta: SharedString::new(),
        pending: false,
        status_due: false,
        failed: false,
        failure: SharedString::new(),
        stopped: false,
        activity_label: SharedString::new(),
        group_id: SharedString::new(),
        expanded: false,
        tools: ModelRc::default(),
        cells: ModelRc::default(),
        artifacts: ModelRc::default(),
        live: LiveRow {
            kind: entry.kind.name().into(),
            key: entry.key.clone().into(),
            status: entry.status.clone().into(),
            title: title.into(),
            meta: entry.meta.clone().into(),
            secondary: secondary.into(),
            reserve: entry.reserve_secondary,
            explaining: entry.explaining,
            lines: if entry.lines.is_empty() {
                ModelRc::default()
            } else {
                ModelRc::new(VecModel::from(entry.lines.iter().map(|l| SharedString::from(l.as_str())).collect::<Vec<_>>()))
            },
            more: entry.more.clone().into(),
            text: entry.text.clone().into(),
            expandable: entry.expandable,
            expanded: entry.expanded,
            shimmer: tone.into(),
            letters: if letters.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(letters)) },
            stop: entry.stop.clone().into(),
        },
        receipt: crate::ReceiptRow::default(),
        prompt: crate::PromptRow::default(),
        work_key: SharedString::new(),
        work_open: false,
        work_box: SharedString::new(),
        error: crate::ErrorCard::default(),
    }
}

/// Markdown as message blocks, parsed whole.
pub(crate) fn message_blocks(text: &str) -> Vec<crate::MessageBlock> {
    clarp_engine::blocks::blocks(text).iter().map(|b| crate::view::message_block(b, false)).collect()
}

/// A streaming message's blocks, cached per item: the blocks up to the last
/// blank line outside a code fence never change as the text grows, so they
/// are parsed (and styled) once and only the tail after them again.
#[derive(Default)]
pub(crate) struct BlockCache {
    /// Item key → the committed text and its blocks.
    entries: std::collections::HashMap<String, (String, Vec<crate::MessageBlock>)>,
    /// Bytes parsed so far (what the cache saves shows here).
    pub(crate) parsed: usize,
}

impl BlockCache {
    pub(crate) fn blocks(&mut self, key: &str, text: &str) -> Vec<crate::MessageBlock> {
        let point = clarp_core::stream_text::commit_point(text);
        // Only the open turns' messages are kept: an old one is parsed again
        // if it is ever needed.
        if self.entries.len() > 64 && !self.entries.contains_key(key) {
            self.entries.clear();
        }
        let entry = self.entries.entry(key.to_owned()).or_default();
        // Text that no longer extends what was committed starts afresh.
        if !text.starts_with(entry.0.as_str()) || entry.0.len() > point {
            *entry = Default::default();
        }
        if point > entry.0.len() {
            let fresh = &text[entry.0.len()..point];
            self.parsed += fresh.len();
            entry.1.extend(message_blocks(fresh));
            entry.0 = text[..point].to_owned();
        }
        let tail = &text[point..];
        self.parsed += tail.len();
        let mut blocks = entry.1.clone();
        blocks.extend(message_blocks(tail));
        blocks
    }
}

/// Maximum entries kept in [`Pacer`] so multi-day sessions do not accumulate
/// reveal state for every historical streamed message.
const MAX_PACER_ENTRIES: usize = 128;

/// The paced reveal of streaming messages: how much of each item's text
/// shows. New text flows out in word steps within a few frames instead of
/// landing in bursts as the Host's appends arrive.
#[derive(Default)]
pub(crate) struct Pacer {
    shown: std::collections::HashMap<String, usize>,
    /// Frames each message took to show (for the checks).
    frames: std::collections::HashMap<String, usize>,
    order: std::collections::VecDeque<String>,
}

impl Pacer {
    fn touch_and_evict(&mut self, key: &str) {
        if !self.shown.contains_key(key) {
            self.order.push_back(key.to_owned());
            while self.shown.len() >= MAX_PACER_ENTRIES {
                let Some(oldest) = self.order.pop_front() else { break };
                self.shown.remove(&oldest);
                self.frames.remove(&oldest);
            }
        }
    }

    /// The part of `text` to show now. A message first seen settled (or long,
    /// opening a chat mid-answer) shows whole.
    pub(crate) fn visible<'a>(&mut self, key: &str, text: &'a str, running: bool) -> &'a str {
        self.touch_and_evict(key);
        let shown = *self.shown.entry(key.to_owned()).or_insert(if running && text.len() < 400 { 0 } else { text.len() });
        let mut end = shown.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    }

    /// One frame: every message behind its text moves on. True while any
    /// still is.
    pub(crate) fn advance(&mut self, texts: &[(String, usize, String)]) -> bool {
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

    pub(crate) fn frames(&self, key: &str) -> usize {
        self.frames.get(key).copied().unwrap_or(0)
    }

    pub(crate) fn behind(&self, key: &str, text: &str) -> bool {
        self.shown.get(key).is_some_and(|s| *s < text.len())
    }
}

thread_local! {
    pub(crate) static BLOCKS: std::cell::RefCell<BlockCache> = std::cell::RefCell::default();
    pub(crate) static PACER: std::cell::RefCell<Pacer> = std::cell::RefCell::default();
    static PACING: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    /// The full text of each message being revealed: key → text.
    static TARGETS: std::cell::RefCell<Vec<(String, usize, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Paces the presented messages: each entry's text becomes what shows now,
/// and the frame clock runs while any is behind.
pub(crate) fn pace(presented: &mut Presented) {
    let mut targets = Vec::new();
    PACER.with(|p| {
        let mut pacer = p.borrow_mut();
        for entry in presented.entries.iter_mut().filter(|e| e.kind == Kind::Message) {
            let running = entry.status == "running" || entry.status == "pending";
            let full = std::mem::take(&mut entry.text);
            entry.text = pacer.visible(&entry.key, &full, running).to_owned();
            if pacer.behind(&entry.key, &full) {
                targets.push((entry.key.clone(), 0, full));
            }
        }
    });
    let behind = !targets.is_empty();
    TARGETS.with(|t| *t.borrow_mut() = targets);
    PACING.with(|p| {
        let mut pacing = p.borrow_mut();
        match (behind, pacing.is_some()) {
            (true, false) => {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(33), || {
                    let targets = TARGETS.with(|t| t.borrow().clone());
                    PACER.with(|p| p.borrow_mut().advance(&targets));
                    if let Some(app) = crate::app() {
                        app.tick_live();
                    }
                });
                *pacing = Some(timer);
            }
            (false, true) => *pacing = None,
            _ => {}
        }
    });
}

/// A message entry's blocks through the committed-block cache.
pub(crate) fn cached_blocks(entry: &Entry) -> Vec<crate::MessageBlock> {
    if entry.kind != Kind::Message {
        return Vec::new();
    }
    BLOCKS.with(|b| b.borrow_mut().blocks(&entry.key, &entry.text))
}

thread_local! {
    static TICKER: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
}

/// Runs the half-second clock while a pane shows something running, so
/// elapsed times move; stops it when nothing does.
pub(crate) fn keep_ticking(running: bool) {
    TICKER.with(|t| {
        let mut ticker = t.borrow_mut();
        match (running, ticker.is_some()) {
            (true, false) => {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), || {
                    if let Some(app) = crate::app() {
                        app.tick_live();
                    }
                });
                *ticker = Some(timer);
            }
            (false, true) => *ticker = None,
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{BlockCache, Pacer, message_blocks, row, shimmer, shimmer_colours};

    /// A message streamed in small appends parses each committed block
    /// once: the work is the tail, not the whole text every time.
    #[test]
    fn a_streaming_message_parses_only_its_tail() {
        let paragraphs: Vec<String> = (0..20).map(|i| format!("Paragraph {i} says **something** with `code` in it.")).collect();
        let full = paragraphs.join("\n\n") + "\n\n```sh\ncargo test\n```\n\nDone.";
        let mut cache = BlockCache::default();
        let (mut whole, mut end) = (0, 0);
        while end < full.len() {
            end = (end + 7).min(full.len());
            while !full.is_char_boundary(end) {
                end += 1;
            }
            cache.blocks("live:m", &full[..end]);
            whole += end;
        }
        assert!(cache.parsed * 5 < whole, "parsed {} bytes, re-parsing would be {whole}", cache.parsed);
        let cached = cache.blocks("live:m", &full);
        let fresh = message_blocks(&full);
        // Committed paragraphs stay blocks of their own (that is what is
        // cached); otherwise the same blocks as parsing it whole.
        let kinds = |blocks: &[crate::MessageBlock]| {
            let mut kinds: Vec<String> = blocks.iter().map(|b| b.kind.to_string()).collect();
            kinds.dedup_by(|a, b| a == "prose" && b == "prose");
            kinds
        };
        assert_eq!(kinds(&cached), kinds(&fresh), "the same blocks as parsing it whole");
        assert_eq!(cached.iter().filter(|b| b.kind == "prose").count(), 21, "each committed paragraph once");
        let code = |blocks: &[crate::MessageBlock]| blocks.iter().filter(|b| b.kind == "code").map(|b| b.text.to_string()).collect::<Vec<_>>();
        assert_eq!(code(&cached), code(&fresh));
        // Text that changed under the cache (not an extension) starts over.
        let other = cache.blocks("live:m", "Something else entirely.\n\nNew.");
        assert_eq!(kinds(&other), kinds(&message_blocks("Something else entirely.\n\nNew.")));
    }

    /// What works shimmers in its kind's tone; nothing settled does, nor a
    /// streaming reply (its growing text is the motion). The work row
    /// shimmers while its turn runs (#653).
    #[test]
    fn only_a_working_row_shimmers_in_its_kind_s_tone() {
        use clarp_core::live_present::Kind;
        for status in ["running", "pending"] {
            for kind in [Kind::Tool, Kind::Explore, Kind::Plan, Kind::Diff, Kind::Fold] {
                assert_eq!(shimmer(kind, status), "accent", "{kind:?} {status}");
            }
            for kind in [Kind::Reasoning, Kind::Compaction] {
                assert_eq!(shimmer(kind, status), "muted", "{kind:?} {status}");
            }
            assert_eq!(shimmer(Kind::Message, status), "", "a streaming reply");
        }
        for status in ["completed", "failed", "interrupted", ""] {
            for kind in [Kind::Tool, Kind::Explore, Kind::Reasoning, Kind::Compaction, Kind::Plan, Kind::Diff, Kind::Fold] {
                assert_eq!(shimmer(kind, status), "", "{kind:?} {status} has settled");
            }
        }
    }

    /// A running tool's row carries its tone and its label letter by letter;
    /// once it settles, neither.
    #[test]
    fn a_running_row_carries_its_letters_until_it_settles() {
        use clarp_core::live_present::{Entry, Kind};
        use slint::Model;
        let running = Entry { key: "live:t".into(), kind: Kind::Tool, status: "running".into(), title: "Running npm ✓".into(), ..Entry::default() };
        let built = row_of(&running);
        assert_eq!(built.live.shimmer, "accent");
        let letters: Vec<String> = built.live.letters.iter().map(|l| l.to_string()).collect();
        assert_eq!(letters.concat(), "Running npm ✓");
        assert_eq!(letters.len(), 13, "one per character, not per byte");
        let done = row_of(&Entry { status: "completed".into(), title: "Ran npm ✓".into(), ..running });
        assert_eq!(done.live.shimmer, "");
        assert_eq!(done.live.letters.row_count(), 0);
        let thinking = row_of(&Entry { key: "live:r".into(), kind: Kind::Reasoning, status: "running".into(), title: "Thinking…".into(), ..Entry::default() });
        assert_eq!(thinking.live.shimmer, "muted");
    }

    /// A command over several lines (a heredoc) is one line in the row's
    /// label and the line under it, running or settled.
    #[test]
    fn a_multi_line_command_is_one_line_in_its_row() {
        use clarp_core::live_present::{Entry, Kind};
        use slint::Model;
        let running = Entry {
            key: "live:t".into(),
            kind: Kind::Tool,
            status: "running".into(),
            title: "Running python3 - <<'PY'\nfrom pathlib import Path\n\tp = Path('a')\nPY".into(),
            secondary: "python3 - <<'PY'\nprint(1)\nPY".into(),
            ..Entry::default()
        };
        let built = row_of(&running);
        assert_eq!(built.live.title, "Running python3 - <<'PY' from pathlib import Path p = Path('a') PY");
        assert_eq!(built.live.secondary, "python3 - <<'PY' print(1) PY");
        let letters: Vec<String> = built.live.letters.iter().map(|l| l.to_string()).collect();
        assert_eq!(letters.concat(), built.live.title.as_str(), "the shimmer's letters are the one line");
        let done = row_of(&Entry { status: "completed".into(), title: "Ran python3 - <<'PY'\nprint(1)\nPY".into(), ..running });
        assert_eq!(done.live.title, "Ran python3 - <<'PY' print(1) PY");
    }

    fn row_of(entry: &clarp_core::live_present::Entry) -> crate::MessageRow {
        row(entry, Vec::new())
    }

    /// Every theme's shimmer stays readable at both ends (3:1 on the window,
    /// the large-text and interface minimum) and its glow visibly differs
    /// from the rest, Hacker, Word and Sepia included.
    #[test]
    fn the_shimmer_is_readable_and_visible_in_every_theme() {
        use clarp_core::reading_theme::{contrast, themes};
        let mut seen = Vec::new();
        for theme in themes() {
            let id = theme.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
            let window = theme.get("window").and_then(|v| v.as_str()).unwrap_or_default();
            for tone in ["accent", "mutedText"] {
                let (low, high) = shimmer_colours(theme, tone).unwrap_or_else(|| panic!("{id} has a {tone} shimmer"));
                assert!(contrast(&low, window) >= 3.0, "{id} {tone}: rest {low} on {window} is {:.2}:1", contrast(&low, window));
                assert!(contrast(&high, window) >= 3.0, "{id} {tone}: glow {high} on {window} is {:.2}:1", contrast(&high, window));
                assert!(contrast(&low, &high) >= 1.5, "{id} {tone}: the glow {high} hardly differs from {low}: {:.2}:1", contrast(&low, &high));
            }
            seen.push(id);
        }
        for id in ["hacker", "word", "sepia"] {
            assert!(seen.iter().any(|s| s == id), "{id} is among the themes checked");
        }
    }

    #[test]
    fn the_pacer_reveals_a_running_message_and_shows_a_settled_one_whole() {
        let mut pacer = Pacer::default();
        let text = "Let me look at the parser and its tests.";
        assert_eq!(pacer.visible("live:a", text, true), "", "a running message starts from nothing");
        let targets = vec![("live:a".to_owned(), 0, text.to_owned())];
        let mut frames = 0;
        while pacer.advance(&targets) {
            frames += 1;
            let shown = pacer.visible("live:a", text, true);
            assert!(text.starts_with(shown) && shown.len() < text.len());
        }
        assert_eq!(pacer.visible("live:a", text, true), text);
        assert!(frames >= 2, "{frames}");
        assert_eq!(pacer.visible("live:b", text, false), text, "settled at first sight: whole");
    }

    #[test]
    fn pacer_evicts_oldest_entries_beyond_bound() {
        let mut pacer = Pacer::default();
        for i in 0..(super::MAX_PACER_ENTRIES + 24) {
            let key = format!("live:msg:{i}");
            let _ = pacer.visible(&key, "hello world", false);
        }
        assert!(pacer.shown.len() <= super::MAX_PACER_ENTRIES);
        assert!(!pacer.shown.contains_key("live:msg:0"));
        assert!(pacer.shown.contains_key(&format!("live:msg:{}", super::MAX_PACER_ENTRIES + 23)));
    }
}
