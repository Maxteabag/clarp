//! The chat's scrolling (`--check scroll`), measured on screen: where the
//! transcript's rows are drawn relative to its viewport, read through the
//! rows' accessible ids. A long chat of rows that differ in height (prose,
//! code, tables, lists, tool calls, user bubbles) opens at its latest
//! message, follows a streaming reply, holds a reader who scrolled up while
//! the agent works, reaches its true end by wheel, Page Down and End, and
//! keeps the reader's place while an older page loads above.

mod jump;
mod motion;
mod reader;

pub(super) use jump::scroll_jump_check;
pub(super) use motion::{scroll_flash_check, scroll_paint_check, scroll_shake_check};
pub(super) use reader::scroll_check;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::{Stage, app_now, check, control, report, rows, run_stages, shot};
use crate::headless;

/// The transcript's viewport and the rows drawn in it (window coordinates).
#[derive(Debug, Clone, Default)]
struct Geo {
    left: f32,
    width: f32,
    top: f32,
    bottom: f32,
    /// (row id, top, bottom), top to bottom.
    rows: Vec<(String, f32, f32)>,
}

impl Geo {
    fn find(&self, id: &str) -> Option<(f32, f32)> {
        self.rows.iter().find(|r| r.0 == id).map(|r| (r.1, r.2))
    }

    /// The topmost row showing in the viewport and its top's distance from
    /// the viewport's top.
    fn anchor(&self) -> Option<(String, f32)> {
        self.rows.iter().find(|r| r.2 > self.top + 1.0 && r.1 < self.bottom).map(|r| (r.0.clone(), r.1 - self.top))
    }

    fn drawn(&self) -> String {
        let shown: Vec<&(String, f32, f32)> = self.rows.iter().filter(|r| r.2 > self.top && r.1 < self.bottom).collect();
        match (shown.first(), shown.last()) {
            (Some(first), Some(last)) => format!("{} rows drawn, {}..{}", shown.len(), first.0, last.0),
            _ => "no rows drawn".into(),
        }
    }
}

fn geometry() -> Geo {
    use i_slint_backend_testing::ElementQuery;
    let Some(window) = crate::window() else { return Geo::default() };
    // The viewport is the Transcript itself (found by its type, which
    // needs the debug build's element info); rows by their accessible ids.
    let found = ElementQuery::from_root(&window)
        .match_predicate(|e| e.type_name().is_some_and(|t| t == "Transcript") || e.accessible_id().is_some_and(|id| id.starts_with("row:")))
        .find_all();
    let mut geo = Geo::default();
    for element in found {
        let (position, size) = (element.absolute_position(), element.size());
        // The transcript's own id is its pane's ("chat:…").
        match element.accessible_id() {
            Some(id) if id.starts_with("row:") => {
                if size.height > 0.0 {
                    geo.rows.push((id.trim_start_matches("row:").to_owned(), position.y, position.y + size.height));
                }
            }
            _ => (geo.left, geo.width, geo.top, geo.bottom) = (position.x, size.width, position.y, position.y + size.height),
        }
    }
    geo.rows.sort_by(|a, b| a.1.total_cmp(&b.1));
    if geo.bottom <= geo.top {
        check(false, "the transcript's viewport is found (the checks need a debug build's element debug info)");
    }
    geo
}

fn last_id() -> String {
    crate::window().map(|w| rows(&w)).and_then(|r| r.last().map(|r| r.id.to_string())).unwrap_or_default()
}

/// Whether the chat's last row is drawn with its bottom edge inside the
/// viewport, and the numbers either way.
pub(super) fn last_row_visible() -> (bool, String) {
    let geo = geometry();
    let id = last_id();
    match geo.find(&id) {
        Some((top, bottom)) => {
            // A row's accessible box leaves out its padding (half the
            // message spacing above and below), which the gap under it at
            // the end shows: a row that fits the view only without it is
            // cut at its top by the rest of the padding, as it should be.
            let padding = (geo.bottom - bottom).max(0.0);
            let fits = bottom - top + 2.0 * padding <= geo.bottom - geo.top + 1.0;
            let ok = bottom <= geo.bottom + 1.0 && bottom > geo.top + 1.0 && (top >= geo.top - 1.0 || !fits);
            (ok, format!("last row {id} at {top:.1}..{bottom:.1}, viewport {:.1}..{:.1} (gap {:.1}px; {})", geo.top, geo.bottom, geo.bottom - bottom, geo.drawn()))
        }
        None => (false, format!("last row {id} is not drawn (viewport {:.1}..{:.1}; {})", geo.top, geo.bottom, geo.drawn())),
    }
}

/// The topmost row on screen and its distance from the viewport's top.
pub(super) fn anchor_now() -> Option<(String, f32)> {
    geometry().anchor()
}

/// Row `id`'s place on screen, as `anchor_moved` compares it.
pub(super) fn place_of(id: &str) -> Option<(String, f32)> {
    let geo = geometry();
    geo.find(id).map(|(top, _)| (id.to_owned(), top - geo.top))
}

/// The drawn height of row `id` (0 when it is not drawn).
pub(super) fn row_height(id: &str) -> f32 {
    geometry().find(id).map_or(0.0, |(top, bottom)| bottom - top)
}

/// The reader's wheel, `px` up the chat.
pub(super) fn wheel_up(px: f32) {
    wheel(px);
}

/// How far the anchor row moved on screen since it was recorded.
pub(super) fn anchor_moved(anchor: &(String, f32)) -> (bool, String) {
    let geo = geometry();
    match geo.find(&anchor.0) {
        Some((top, _)) => {
            let moved = (top - geo.top) - anchor.1;
            (moved.abs() <= 1.0, format!("row {} moved {moved:.1}px ({:.1} → {:.1} from the top; {})", anchor.0, anchor.1, top - geo.top, geo.drawn()))
        }
        None => (false, format!("row {} is no longer drawn ({})", anchor.0, geo.drawn())),
    }
}

fn wheel(delta_y: f32) {
    let geo = geometry();
    headless::wheel(geo.left + geo.width / 2.0, (geo.top + geo.bottom) / 2.0, delta_y);
}

/// Whether row `id`'s first line is at the viewport's top (its box starts
/// within the row's top padding of it), and the numbers either way.
fn at_top(id: &str) -> (bool, String) {
    let geo = geometry();
    match geo.find(id) {
        Some((top, bottom)) => {
            let from = top - geo.top;
            ((-1.0..=16.0).contains(&from), format!("row {id} at {top:.1}..{bottom:.1}, {from:.1}px below the viewport's top {:.1} ({})", geo.top, geo.drawn()))
        }
        None => (false, format!("row {id} is not drawn ({})", geo.drawn())),
    }
}

/// Whether the open pane shows the jump-to-latest dot (more below).
fn news() -> bool {
    app_now().active_view().is_some_and(|v| v.news)
}

const LOREM: &str = "The agent reads the failing test, finds the stale fixture and rewrites it so the suite runs green again. ";

/// The streaming reply after `step` updates: paragraphs and code blocks.
fn streamed(step: usize) -> String {
    let mut text = String::from("Working on it.");
    for n in 0..step {
        text.push_str(&format!("\n\nPart {n}. {}", LOREM.repeat(2 + n)));
        if n % 2 == 1 {
            text.push_str(&format!("\n\n```sh\n{}\n```", (0..4 + n).map(|i| format!("cargo test case_{i}")).collect::<Vec<_>>().join("\n")));
        }
    }
    text
}

fn upsert(session: &str, turns: serde_json::Value) -> bool {
    let sent = control("/__control/upsert", &json!({"session": session, "turns": turns}));
    if let Err(error) = &sent {
        check(false, &format!("the Host takes an update: {error}"));
    }
    sent.is_ok()
}

/// Whether the chat's row `id` holds `text` (the update has landed).
fn holds(id: &str, text: &str) -> bool {
    let app = app_now();
    let engine = app.engine.borrow();
    engine.conversation(engine.selected_session()).is_some_and(|c| c.rows().iter().any(|m| m.id == id && m.text == text))
}

fn has_row(id: &str) -> bool {
    crate::window().map(|w| rows(&w)).is_some_and(|r| r.iter().any(|r| r.id == id))
}

/// Ids of rows with their own tool calls, before and after the drawn rows.
fn tool_rows_around() -> (Option<String>, Option<String>) {
    let geo = geometry();
    let rows = crate::window().map(|w| rows(&w)).unwrap_or_default();
    let index = |id: &str| rows.iter().position(|r| r.id == id);
    let shown: Vec<usize> = geo.rows.iter().filter(|r| r.2 > geo.top && r.1 < geo.bottom).filter_map(|r| index(&r.0)).collect();
    let (Some(&first), Some(&last)) = (shown.iter().min(), shown.iter().max()) else { return (None, None) };
    let tools = |i: &usize| !rows[*i].activity_label.is_empty() && rows[*i].group_id.is_empty() && !rows[*i].expanded;
    let above = (0..first.saturating_sub(3)).rev().find(tools).map(|i| rows[i].id.to_string());
    let below = (last + 1..rows.len()).find(tools).map(|i| rows[i].id.to_string());
    (above, below)
}

fn toggle(id: &str) {
    if let Some(window) = crate::window() {
        window.invoke_toggle_activity(app_now().active_id(), id.into(), "".into());
    }
}

fn expanded(id: &str) -> bool {
    crate::window().map(|w| rows(&w)).is_some_and(|r| r.iter().any(|r| r.id == id && r.expanded))
}


fn event(body: serde_json::Value) {
    if let Err(error) = control("/__control/event", &body) {
        check(false, &format!("the Host pushes an event: {error}"));
    }
}

fn agent_state(session: &str, state: &str) {
    if let Err(error) = control("/__control/agent", &json!({"session": session, "set": {"latest_state": state}})) {
        check(false, &format!("the Host takes the agent's state: {error}"));
    }
    event(json!({"type": "agent-state", "session": session, "kind": state, "ts": 1}));
}

type AgentStep = (String, Box<dyn Fn()>);

/// One working turn of an agent as the Host reports it: it starts
/// thinking, runs tools (activity rows that come and go), files tool-only
/// turns, streams a live reply that grows, then the durable reply
/// replaces the live row and the agent goes idle.
fn agent_turn(session: &'static str, turn: usize) -> Vec<AgentStep> {
    let id = move |name: &str| format!("{session}-t{turn}-{name}");
    let mut steps: Vec<AgentStep> = vec![
        ("the agent starts thinking".into(), Box::new(move || agent_state(session, "thinking"))),
        ("a tool starts".into(), Box::new(move || {
            agent_state(session, "tool");
            event(json!({"type": "agent-activity", "session": session, "state": "tool", "activity_tool": "Read",
                         "activity_file_path": format!("src/file{turn}.rs"), "activity_summary": format!("src/file{turn}.rs"), "activity_status": "running"}));
            event(json!({"type": "agent-activity", "session": session, "state": "tool", "activity_tool": "Bash",
                         "activity_summary": "cargo test --workspace", "activity_status": "running"}));
        })),
        ("the tools finish and are filed".into(), Box::new(move || {
            event(json!({"type": "agent-activity", "session": session, "state": "tool", "activity_tool": "Read",
                         "activity_file_path": format!("src/file{turn}.rs"), "activity_summary": format!("src/file{turn}.rs"), "activity_status": "ok"}));
            upsert(session, json!([
                {"id": id("tool-a"), "role": "assistant", "text": "", "tools": [{"name": "Read", "file_path": format!("src/file{turn}.rs"), "status": "completed", "result": "fn main() {}"}]},
                {"id": id("tool-b"), "role": "assistant", "text": "", "tools": [{"name": "Bash", "command": "cargo test --workspace", "status": "completed", "result": "test result: ok. 41 passed"}]}]));
        })),
        ("the agent thinks again".into(), Box::new(move || agent_state(session, "thinking"))),
    ];
    for n in 0..4 {
        steps.push((format!("the live reply grows ({n})"), Box::new(move || {
            upsert(session, json!([{"id": id("live"), "role": "assistant", "kind": "live", "text": streamed(n)}]));
        })));
    }
    steps.push(("the durable reply replaces the live one".into(), Box::new(move || {
        upsert(session, json!([{"id": id("reply"), "role": "assistant", "text": streamed(4)}]));
    })));
    steps.push(("the agent goes idle".into(), Box::new(move || agent_state(session, "idle"))));
    steps
}

/// A stage that plays `steps`, 500 ms apart, and checks after each that
/// the reader's first visible row has not moved from where it was when
/// the stage began.
fn reader_holds(state: Rc<RefCell<State>>, label: &'static str, steps: Vec<AgentStep>) -> Stage {
    (label, Box::new(move |_, _, _| {
        let mut st = state.borrow_mut();
        if st.step == 0 {
            st.anchor = geometry().anchor();
            st.since = None;
        }
        if st.step > 0 {
            if st.since.is_none() {
                st.since = Some(Instant::now());
            }
            if !settled(&st, 500) {
                return false;
            }
            let Some(anchor) = st.anchor.clone() else {
                check(false, &format!("{label}: a row shows"));
                return true;
            };
            let (held, numbers) = anchor_moved(&anchor);
            check(held && !report().follows, &format!("{label}, {}: the reader stays put (follows {}): {numbers}", steps[st.step - 1].0, report().follows));
        }
        st.since = None;
        if st.step == steps.len() {
            st.step = 0;
            return true;
        }
        (steps[st.step].1)();
        st.step += 1;
        false
    }))
}

/// The row drawn nearest the viewport's middle and its top's distance
/// from the viewport's top: it stays drawn through a wheel notch.
fn middle_row() -> Option<(String, f32)> {
    let geo = geometry();
    let middle = (geo.top + geo.bottom) / 2.0;
    geo.rows
        .iter()
        .filter(|r| r.2 > geo.top && r.1 < geo.bottom)
        .min_by(|a, b| (a.1 - middle).abs().total_cmp(&(b.1 - middle).abs()))
        .map(|r| (r.0.clone(), r.1 - geo.top))
}

/// A stage of `count` wheel notches of `delta`, 300 ms apart: each must
/// move the rows by exactly `delta` on screen (the wheel's own distance),
/// whatever the agent does meanwhile (`stream`: a reply growing each notch).
fn wheel_steps(state: Rc<RefCell<State>>, label: &'static str, delta: f32, count: usize, stream: Option<&'static str>) -> Stage {
    (label, Box::new(move |_, _, _| {
        let mut st = state.borrow_mut();
        if st.step > 0 {
            if st.since.is_none() {
                st.since = Some(Instant::now());
            }
            if !settled(&st, 300) {
                return false;
            }
            if let Some(anchor) = st.anchor.clone() {
                let geo = geometry();
                let line = match geo.find(&anchor.0) {
                    Some((top, _)) => {
                        let moved = (top - geo.top) - anchor.1;
                        let ok = (moved - delta).abs() <= 2.0;
                        if !ok {
                            st.still += 1;
                        }
                        format!("{}notch {}: {} moved {moved:.1}px", if ok { "" } else { "WRONG " }, st.step, anchor.0)
                    }
                    None => {
                        st.still += 1;
                        format!("WRONG notch {}: {} vanished ({})", st.step, anchor.0, geo.drawn())
                    }
                };
                st.target.push_str(&line);
                st.target.push_str("; ");
            }
        }
        st.since = None;
        if st.step == count {
            if let Some(session) = stream {
                upsert(session, json!([{"id": format!("{session}-{}", label.replace(' ', "-")), "role": "assistant", "kind": "", "text": streamed(count)}]));
            }
            let wrong = st.still;
            check(wrong == 0, &format!("{label}: every notch of {delta}px moves the rows {delta}px ({wrong} of {count} wrong): {}", st.target));
            check(!report().follows, &format!("{label}: the reader is not following"));
            st.step = 0;
            st.still = 0;
            st.target.clear();
            return true;
        }
        if st.step == 0 {
            st.still = 0;
            st.target.clear();
        }
        if let Some(session) = stream {
            upsert(session, json!([{"id": format!("{session}-{}", label.replace(' ', "-")), "role": "assistant", "kind": "live", "text": streamed(st.step)}]));
        }
        st.anchor = middle_row();
        wheel(delta);
        st.step += 1;
        false
    }))
}

#[derive(Default)]
struct State {
    step: usize,
    since: Option<Instant>,
    anchor: Option<(String, f32)>,
    offset: f32,
    still: usize,
    target: String,
    below: Option<String>,
    above: Option<String>,
}

/// Wheels (or presses) once per poll until the offset stops changing; true
/// once it has held still for three polls or `limit` turns were taken.
fn until_still(state: &mut State, limit: usize, act: impl Fn()) -> bool {
    let offset = report().offset;
    if (offset - state.offset).abs() < 0.5 {
        state.still += 1;
    } else {
        state.still = 0;
    }
    state.offset = offset;
    state.step += 1;
    if state.still >= 3 || state.step > limit {
        return true;
    }
    act();
    false
}

fn settled(state: &State, ms: u64) -> bool {
    state.since.is_some_and(|s| s.elapsed() >= Duration::from_millis(ms))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}
