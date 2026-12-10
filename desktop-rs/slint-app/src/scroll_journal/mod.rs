//! The scroll journal: one line on stderr (so in /var/tmp/clarp-slint.log)
//! for every move of a transcript's offset that was not the reader's own
//! wheel or touchpad, with its cause, and for every jump of over a viewport
//! nobody asked for. "The chat jumped far up" can then be traced to what
//! moved it. Following the latest is silent unless it moves the reader up;
//! each pane and cause logs at most a few lines per ten seconds.
//!
//! The dashcam: each pane keeps what its last three seconds of drawn
//! frames showed (offset, heights, place, the row across the top, follow,
//! row count) and what happened before each (rows in or out, a height,
//! a live tick, a reload, a re-estimate, a pin, the reader's own scroll).
//! A flash (the chat drawn a viewport or more away, or with another row
//! across its top, and back within three frames, nobody scrolling) writes
//! those frames here and posts them to the primary Host's /clog as one
//! `scroll_flash` event, at most once per pane per ten seconds. Smaller
//! unasked movement (a shift, a shake, a layout score; unasked.rs) is found
//! on the same frames and posted as the same event with its own `rule`, at
//! most once per rule a minute across windows. All of it only while
//! Settings → Diagnostics → "Scroll dashcam" is on.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// One move, as the transcript reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Move {
    pub pane: String,
    /// follow, jump-latest, seek, load-older, key:<key>, unexplained, or a
    /// list reset (reset:<why>, from the app).
    pub cause: String,
    pub old: f32,
    pub new: f32,
    /// Where the offset was and is in the chat: 0 the top, 1 the end.
    pub old_place: f32,
    pub new_place: f32,
    pub content: f32,
    pub viewport: f32,
    pub at_end: bool,
    pub follow: bool,
    pub rows: i32,
}

impl Move {
    /// How many viewports up (positive) or down the reader was carried.
    /// From past the end (blank below the last row) back to it is not up.
    fn viewports_up(&self) -> f32 {
        let range = (self.content - self.viewport).max(0.0);
        (self.old_place.min(1.0) - self.new_place) * range / self.viewport.max(1.0)
    }

    /// Following pins the end on every streamed update: only a pin that
    /// carried the reader up (which it never should) is worth a line.
    fn wanted(&self) -> bool {
        // The reader's own scroll is told to the dashcam only.
        self.cause != "reader" && (self.cause != "follow" || self.viewports_up() > 1.0)
    }

    fn line(&self, clock: &str, suppressed: u32) -> String {
        let row = |place: f32| (place.clamp(0.0, 1.0) * (self.rows - 1).max(0) as f32).round() as i32;
        let up = self.viewports_up();
        let more = if suppressed > 0 { format!(" ({suppressed} more like it not logged)") } else { String::new() };
        format!(
            "scroll {clock} pane={} cause={} offset {:.0} -> {:.0} place {:.3} -> {:.3} (row ~{} -> ~{} of {}; {:.1} viewports {}) content {:.0} viewport {:.0} at-end {} follow {}{more}",
            self.pane,
            self.cause,
            self.old,
            self.new,
            self.old_place,
            self.new_place,
            row(self.old_place),
            row(self.new_place),
            self.rows,
            up.abs(),
            if up >= 0.0 { "up" } else { "down" },
            self.content,
            self.viewport,
            self.at_end,
            self.follow,
        )
    }
}

const WINDOW: Duration = Duration::from_secs(10);
const LINES_PER_WINDOW: u32 = 6;

/// The rate limit: per pane and cause, lines in the current window and
/// those left out.
#[derive(Default)]
pub struct Journal {
    windows: HashMap<(String, String), (Instant, u32, u32)>,
}

impl Journal {
    /// The line to log for `entry` at `now`, if any.
    pub fn record(&mut self, entry: &Move, now: Instant, clock: &str) -> Option<String> {
        if !entry.wanted() {
            return None;
        }
        let window = self.windows.entry((entry.pane.clone(), entry.cause.clone())).or_insert((now, 0, 0));
        if now.duration_since(window.0) >= WINDOW {
            window.0 = now;
            window.1 = 0;
        }
        if window.1 >= LINES_PER_WINDOW {
            window.2 += 1;
            return None;
        }
        window.1 += 1;
        let suppressed = std::mem::take(&mut window.2);
        Some(entry.line(clock, suppressed))
    }
}

thread_local! {
    static JOURNAL: std::cell::RefCell<Journal> = std::cell::RefCell::default();
    /// The causes of the lines logged, oldest first (for the checks).
    static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Logs `entry` (rate-limited); the dashcam hears of every move.
pub fn record(entry: Move) {
    event(&entry.pane, &entry.cause);
    if !entry.wanted() {
        return;
    }
    let clock = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
    if let Some(line) = JOURNAL.with(|j| j.borrow_mut().record(&entry, Instant::now(), &clock)) {
        eprintln!("{line}");
        LOGGED.with(|l| l.borrow_mut().push(entry.cause));
    }
}

/// The causes of every line logged so far.
pub fn logged() -> Vec<String> {
    LOGGED.with(|l| l.borrow().clone())
}

/// The app emptied a pane's transcript to fill it again (`why`: another
/// chat, or a view setting that changes every row): the list starts over
/// at its top, so the lines after this one say where it went.
pub fn reset(pane: &str, why: &str, rows: usize) {
    event(pane, &format!("reset:{why}"));
    record(Move {
        pane: pane.to_owned(),
        cause: format!("reset:{why}"),
        old: 0.0,
        new: 0.0,
        old_place: 1.0,
        new_place: 0.0,
        content: 0.0,
        viewport: 0.0,
        at_end: false,
        follow: false,
        rows: rows as i32,
    });
}

// ---- The dashcam ----

/// What a transcript showed: its offset, content and viewport heights, the
/// row across its top (id and index), whether it followed the latest and
/// its row count; where the top row is drawn (y in the viewport) and its
/// height, and the row across the bottom (id, y, height).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Shot {
    pub offset: f32,
    pub content: f32,
    pub viewport: f32,
    pub top: String,
    pub top_index: i32,
    pub follow: bool,
    pub rows: i32,
    pub top_y: f32,
    pub top_h: f32,
    pub bottom: String,
    pub bottom_y: f32,
    pub bottom_h: f32,
    /// The bottom row is a trailing live row, not a message: the Running box
    /// or another live-only row (author "live"), or a send still pending,
    /// failed or withdrawn. Rows sliding up above only such rows while the
    /// chat follows its end are the follow slide.
    pub bottom_trailing: bool,
}

impl Shot {
    fn range(&self) -> f32 {
        (self.content - self.viewport).max(0.0)
    }

    /// Where the offset is in the chat: 0 the top, 1 the end (past 1: blank
    /// below the last row).
    pub fn place(&self) -> f32 {
        if self.content > self.viewport { -self.offset / self.range() } else { 1.0 }
    }

    /// How far apart two pictures of the chat are, in px of the chat: the
    /// places' distance over the larger range, so a re-estimate of the rows'
    /// heights (the offset moves, the place holds) is not a move.
    fn distance(&self, other: &Shot) -> f32 {
        (self.place() - other.place()).abs() * self.range().max(other.range())
    }
}

/// One drawn frame: when (since launch), what it showed, and what happened
/// since the frame before.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub at: Duration,
    pub shot: Shot,
    pub events: Vec<String>,
}

/// How long each pane's frames are kept, and at most how many.
const KEEP: Duration = Duration::from_secs(3);
const MOST_FRAMES: usize = 400;
/// A jump that comes back within this many frames is a flash.
const BACK_WITHIN: usize = 3;
/// At most one flash per pane is recorded and posted in this time.
const FLASH_EVERY: Duration = Duration::from_secs(10);
/// What happened before one frame: at most this many things.
const EVENTS_PER_FRAME: usize = 12;

/// A flash: the frame drawn away (`jumped`) and the one back (`back`), by
/// when they were drawn, how it showed (`jump_back`: a viewport or more
/// away; `top_flip`: another row across the top) and how many viewports away.
#[derive(Debug, Clone, PartialEq)]
pub struct Flash {
    pub kind: &'static str,
    pub jumped: Duration,
    pub back: Duration,
    pub frames_away: usize,
    pub viewports: f32,
}

/// A move someone asked for (the reader's scroll and keys, a search, a
/// seek, an older page): never a flash. Opening another chat is not one:
/// it starts at the end, so the old chat's end and the new one's are both
/// place 1, and a frame of the new chat anywhere else between them is the
/// flash this looks for.
fn asked(event: &str) -> bool {
    ["reader", "key:", "vim:", "bar:", "seek", "reveal", "load-older"].iter().any(|p| event.starts_with(p))
}

/// The flash that `frames`' newest frame ends, if any: the chat was drawn a
/// viewport or more from where it was (or with a row two or more away
/// across its top) and the newest frame is the first back, within
/// `BACK_WITHIN` frames, with no move anyone asked for in between.
pub fn detect(frames: &[Frame]) -> Option<Flash> {
    let back = frames.len().checked_sub(1)?;
    let now = &frames[back].shot;
    for jumped in back.saturating_sub(BACK_WITHIN).max(1)..back {
        let before = &frames[jumped - 1].shot;
        if frames[jumped - 1..=back].iter().any(|f| f.events.iter().any(|e| asked(e))) {
            continue;
        }
        let away = &frames[jumped..back];
        let viewport = before.viewport.max(1.0);
        let offset_flash = before.distance(&frames[jumped].shot) > viewport
            && away.iter().all(|f| before.distance(&f.shot) > viewport / 2.0)
            && before.distance(now) <= viewport / 2.0;
        // Back in another chat opened since (A, B, then A again) is no return.
        let reopened = frames[jumped..=back].iter().skip(1).any(|f| f.events.iter().any(|e| e.starts_with("reset:")));
        if reopened {
            continue;
        }
        let top_flash = !before.top.is_empty()
            && now.top == before.top
            && away.iter().all(|f| !f.shot.top.is_empty() && f.shot.top != before.top && (f.shot.top_index - before.top_index).abs() >= 2);
        if offset_flash || top_flash {
            let farthest = away.iter().map(|f| before.distance(&f.shot)).fold(0.0, f32::max);
            return Some(Flash {
                kind: if offset_flash { "jump_back" } else { "top_flip" },
                jumped: frames[jumped].at,
                back: frames[back].at,
                frames_away: back - jumped,
                viewports: farthest / viewport,
            });
        }
    }
    None
}

#[derive(Default)]
struct Ring {
    /// Its rows' unasked movement (unasked.rs).
    motion: crate::unasked::Motion,
    /// What the transcript would draw now, and what happened since the
    /// last frame.
    latest: Option<Shot>,
    events: Vec<String>,
    frames: VecDeque<Frame>,
    recorded: Option<Instant>,
    /// Flashes since the last one recorded that were not.
    skipped: u32,
}

/// The panes' rings.
#[derive(Default)]
pub struct Dashcam {
    rings: HashMap<String, Ring>,
    /// Flashes found so far, recorded or not.
    pub seen: usize,
    /// Unasked movement found, by rule (shift, shake, layout_shift),
    /// reported or not.
    pub moved: HashMap<&'static str, usize>,
    /// Those due to be reported, with how many of their rule were held
    /// back before them.
    pub unasked: Vec<(String, crate::unasked::Found, u32)>,
    limit: crate::unasked::Limit,
}

impl Dashcam {
    pub fn shot(&mut self, pane: &str, shot: Shot) {
        self.rings.entry(pane.to_owned()).or_default().latest = Some(shot);
    }

    pub fn event(&mut self, pane: &str, what: &str) {
        let ring = self.rings.entry(pane.to_owned()).or_default();
        if ring.events.len() < EVENTS_PER_FRAME && ring.events.last().is_none_or(|last| last != what) {
            ring.events.push(what.to_owned());
        }
    }

    /// The user's input reached every pane (the window's size, a divider,
    /// the text size).
    pub fn input_all(&mut self) {
        let panes: Vec<String> = self.rings.keys().cloned().collect();
        for pane in panes {
            self.event(&pane, crate::unasked::INPUT);
        }
    }

    /// A frame was drawn at `at`: each pane whose picture changed (or that
    /// something happened to) keeps it. The flashes it ended, by pane, that
    /// are due to be recorded at `now`.
    pub fn drawn(&mut self, at: Duration, now: Instant) -> Vec<(String, Flash, u32)> {
        let mut found = Vec::new();
        for (pane, ring) in &mut self.rings {
            let Some(shot) = ring.latest.clone() else { continue };
            let last = ring.frames.back();
            if last.is_some_and(|f| f.shot == shot) && ring.events.is_empty() {
                continue;
            }
            let mut events = std::mem::take(&mut ring.events);
            // The list re-estimated its rows' heights: the content height
            // changed with nothing drawn or added that would change it.
            if let Some(last) = last
                && (last.shot.content - shot.content).abs() >= 0.5
                && last.shot.rows == shot.rows
                && !events.iter().any(|e| e.starts_with("rows") || e.starts_with("height") || e.starts_with("live"))
            {
                events.push("estimate".into());
            }
            ring.frames.push_back(Frame { at, shot, events });
            while ring.frames.len() > MOST_FRAMES || ring.frames.front().is_some_and(|f| at.saturating_sub(f.at) > KEEP) {
                ring.frames.pop_front();
            }
            let frames = ring.frames.make_contiguous();
            if let [.., before, after] = &*frames {
                for found in ring.motion.frame(before, after) {
                    *self.moved.entry(found.rule).or_default() += 1;
                    if let Some(held) = self.limit.allow(found.rule, now) {
                        self.unasked.push((pane.clone(), found, held));
                    }
                }
            }
            let Some(flash) = detect(&frames[frames.len().saturating_sub(BACK_WITHIN + 2)..]) else { continue };
            self.seen += 1;
            if ring.recorded.is_some_and(|at| now.duration_since(at) < FLASH_EVERY) {
                ring.skipped += 1;
                continue;
            }
            ring.recorded = Some(now);
            found.push((pane.clone(), flash, std::mem::take(&mut ring.skipped)));
        }
        found
    }

    /// A pane's frames now (the flash's, and those drawn since).
    pub fn frames(&self, pane: &str) -> Vec<Frame> {
        self.rings.get(pane).map(|r| r.frames.iter().cloned().collect()).unwrap_or_default()
    }

    /// A pane's shake under way, if one is, and its chat's layout score.
    fn motion(&self, pane: &str) -> (Option<crate::unasked::Tally>, f32) {
        self.rings.get(pane).map_or((None, 0.0), |r| (r.motion.shake.clone(), r.motion.open_score()))
    }

}

/// The local journal's lines for a flash: the flash, then each frame.
pub fn flash_lines(pane: &str, flash: &Flash, frames: &[Frame], skipped: u32, clock: &str) -> Vec<String> {
    let more = if skipped > 0 { format!(" ({skipped} more not recorded)") } else { String::new() };
    let mut lines = vec![format!(
        "scroll-flash {clock} pane={pane} kind={} {:.1} viewports away for {} frame(s), no one scrolling; {} frames follow{more}",
        flash.kind,
        flash.viewports,
        flash.frames_away,
        frames.len()
    )];
    for frame in frames {
        let ms = frame.at.as_secs_f64() * 1000.0 - flash.jumped.as_secs_f64() * 1000.0;
        let mark = if frame.at == flash.jumped { " <- away" } else if frame.at == flash.back { " <- back" } else { "" };
        let s = &frame.shot;
        lines.push(format!(
            "scroll-frame {ms:+.0}ms offset {:.0} content {:.0} viewport {:.0} place {:.3} top #{} {} follow {} rows {} [{}]{mark}",
            s.offset,
            s.content,
            s.viewport,
            s.place(),
            s.top_index,
            s.top,
            s.follow,
            s.rows,
            frame.events.join(", ")
        ));
    }
    lines
}

/// What happened before a frame, as the Host's `scroll_flash` names it:
/// (kind, note), kind reload, insert, remove, height or live. Pins, the
/// list's re-estimates and moves are the local journal's only.
fn host_events(events: &[String]) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for event in events {
        if let Some(why) = event.strip_prefix("reset:") {
            out.push(("reload", why.to_owned()));
        } else if let Some(counts) = event.strip_prefix("rows ") {
            let count = |sign: char| counts.split(' ').find_map(|c| c.strip_prefix(sign)).and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
            let (removed, inserted, updated) = (count('-'), count('+'), count('~'));
            if removed > 0 {
                out.push(("remove", format!("{removed} rows")));
            }
            if inserted > 0 {
                out.push(("insert", format!("{inserted} rows")));
            }
            if updated > 0 {
                out.push(("live", format!("{updated} rows updated")));
            }
        } else if event == "height" {
            out.push(("height", String::new()));
        } else if event == "live" {
            out.push(("live", "tick".to_owned()));
        }
    }
    out
}

/// The shared `scroll_flash` event's detail (every app sends this shape):
/// `chat` the chat's session on the Host it is posted to, `window` the
/// pane, `screen` the viewport's height, `rule` jump_back or top_flip,
/// `frames` [{t ms from the jump, y offset, h content height, top message
/// id, g a gesture}] (only those where y, h or top changed; at most 60),
/// `events` [{t, kind, note}] (at most 30). It stays under the Host's 4 KB
/// detail: the oldest frames go first, then the oldest events, never the
/// flash's own frames.
pub fn flash_detail(chat: &str, pane: &str, flash: &Flash, frames: &[Frame]) -> Value {
    const MOST: usize = 3900;
    const MOST_FRAMES: usize = 60;
    const MOST_EVENTS: usize = 30;
    let ms = |at: Duration| ((at.as_secs_f64() - flash.jumped.as_secs_f64()) * 1000.0).round() as i64;
    let mut kept: Vec<Value> = Vec::new();
    let mut needed = 0;
    let mut last: Option<&Shot> = None;
    let mut events: Vec<Value> = Vec::new();
    for (i, frame) in frames.iter().enumerate() {
        let s = &frame.shot;
        for (kind, note) in host_events(&frame.events) {
            events.push(json!({"t": ms(frame.at), "kind": kind, "note": note}));
        }
        let changed = last.is_none_or(|l| (l.offset - s.offset).abs() >= 0.5 || (l.content - s.content).abs() >= 0.5 || l.top != s.top);
        // The frame before the jump is the flash's too.
        let flash_frame = frames.get(i + 1).is_some_and(|next| next.at >= flash.jumped) || frame.at >= flash.jumped;
        if changed || (flash_frame && frame.at <= flash.back) {
            if flash_frame && needed == 0 {
                needed = kept.len();
            }
            kept.push(json!({"t": ms(frame.at), "y": s.offset.round() as i64, "h": s.content.round() as i64, "top": s.top,
                             "g": frame.events.iter().any(|e| asked(e))}));
            last = Some(s);
        }
    }
    let screen = frames.iter().find(|f| f.at >= flash.jumped).map_or(0.0, |f| f.shot.viewport);
    let mut from_frame = kept.len().saturating_sub(MOST_FRAMES).min(needed);
    let mut from_event = events.len().saturating_sub(MOST_EVENTS);
    loop {
        let detail = json!({
            "chat": chat,
            "window": pane,
            "screen": screen.round() as i64,
            "rule": flash.kind,
            "frames": &kept[from_frame..],
            "events": &events[from_event..],
        });
        if detail.to_string().len() <= MOST || (from_frame >= needed && from_event >= events.len()) {
            return detail;
        }
        if from_frame < needed {
            from_frame += 1;
        } else {
            from_event += 1;
        }
    }
}

/// The build that saw it: the version, and the commit when built by CI.
fn build() -> String {
    match option_env!("GITHUB_SHA") {
        Some(sha) => format!("{}+{}", env!("CARGO_PKG_VERSION"), &sha[..sha.len().min(9)]),
        None => env!("CARGO_PKG_VERSION").to_owned(),
    }
}

/// The `scroll_flash` event's detail for unasked movement (the rule every
/// app shares): `rule` shift, shake or layout_shift; `chat`, `window`,
/// `screen` (the viewport's height), `build`; `score` (the chat's layout
/// score since it opened, or the minute's for a layout_shift of scope
/// `minute`), `step` (shift: px, up negative), `reversals` and `max_step`
/// (shake: so far, as it is posted); `frames` around it [{t ms from it,
/// y offset, h content height, top and ty, th the top row's id, y and
/// height, bot and by the bottom row's id and y, f following, g asked}] and
/// `events` [{t, kind, note}], ids and numbers only, under 3.9 KB: the
/// frames farthest from it go first.
pub fn unasked_detail(chat: &str, pane: &str, found: &crate::unasked::Found, tally: Option<&crate::unasked::Tally>, open_score: f32, frames: &[Frame], held: u32) -> Value {
    const MOST: usize = 3900;
    const MOST_FRAMES: usize = 40;
    let ms = |at: Duration| ((at.as_secs_f64() - found.at.as_secs_f64()) * 1000.0).round() as i64;
    let r = |v: f32| (f64::from(v) * 10.0).round() / 10.0;
    let r4 = |v: f32| (f64::from(v) * 10_000.0).round() / 10_000.0;
    let mut kept: Vec<(i64, Value)> = Vec::new();
    let mut events: Vec<(i64, Value)> = Vec::new();
    for frame in frames {
        let t = ms(frame.at);
        let s = &frame.shot;
        for (kind, note) in host_events(&frame.events) {
            events.push((t, json!({"t": t, "kind": kind, "note": note})));
        }
        kept.push((t, json!({"t": t, "y": r(s.offset), "h": r(s.content), "top": s.top, "ty": r(s.top_y), "th": r(s.top_h),
                             "bot": s.bottom, "by": r(s.bottom_y), "f": s.follow, "g": frame.events.iter().any(|e| crate::unasked::asked(e))})));
    }
    let screen = frames.iter().find(|f| f.at >= found.at).or(frames.last()).map_or(0.0, |f| f.shot.viewport);
    let mut detail = json!({"chat": chat, "window": pane, "screen": screen.round() as i64, "build": build(), "rule": found.rule, "held": held});
    match found.rule {
        "shake" => {
            let (reversals, max_step) = tally.map_or((found.reversals, found.max_step), |t| (t.reversals.max(found.reversals), t.max_step.max(found.max_step)));
            detail["reversals"] = json!(reversals);
            detail["max_step"] = json!(r(max_step));
            detail["score"] = json!(r4(open_score));
        }
        "shift" => {
            detail["step"] = json!(r(found.step));
            detail["score"] = json!(r4(open_score));
        }
        _ => {
            detail["score"] = json!(r4(found.score));
            detail["scope"] = json!(found.scope);
        }
    }
    // The frames nearest it first.
    let by_nearness = |list: &mut Vec<(i64, Value)>, most: usize| {
        list.sort_by_key(|(t, _)| t.abs());
        list.truncate(most);
        list.sort_by_key(|(t, _)| *t);
    };
    by_nearness(&mut kept, MOST_FRAMES);
    by_nearness(&mut events, 30);
    loop {
        detail["frames"] = json!(kept.iter().map(|k| &k.1).collect::<Vec<_>>());
        detail["events"] = json!(events.iter().map(|e| &e.1).collect::<Vec<_>>());
        if detail.to_string().len() <= MOST || (kept.is_empty() && events.is_empty()) {
            return detail;
        }
        let farthest = |list: &Vec<(i64, Value)>| list.iter().map(|(t, _)| t.abs()).max();
        if farthest(&kept) >= farthest(&events) && !kept.is_empty() {
            let i = kept.iter().enumerate().max_by_key(|(_, (t, _))| t.abs()).map(|(i, _)| i).unwrap_or(0);
            kept.remove(i);
        } else {
            let i = events.iter().enumerate().max_by_key(|(_, (t, _))| t.abs()).map(|(i, _)| i).unwrap_or(0);
            events.remove(i);
        }
    }
}

/// Settings → Diagnostics → "Scroll dashcam" (Peter, 23 Nov 2026, via Hazel:
/// keep it, behind a diagnostics setting, off by default). While off the
/// dashcam keeps no frames and posts nothing; the journal's log lines stay.
pub const SETTING: &str = "diagnostics/scrollDashcam";

fn set_dashcam_prop(value: bool) {
    if let Some(window) = crate::window() {
        let book = slint::ComponentHandle::global::<crate::ScrollBook>(&window);
        if book.get_dashcam_on() != value {
            book.set_dashcam_on(value);
        }
    }
}

/// Synchronizes `ScrollBook.dashcam-on` in Slint with the current setting
/// (called at startup and on `Change::Preferences`).
pub fn sync_dashcam_prop() {
    DASHCAM_SETTINGS_REV.with(|r| r.set(None));
    set_dashcam_prop(on());
}

/// Whether the dashcam records: cached by `(app_ptr, settings.revision())` so
/// hot scroll frames and keystrokes skip JSON map lookups when settings did
/// not change, while still picking up direct `settings_mut().set(...)` writes
/// immediately and syncing `ScrollBook.dashcam-on`.
pub fn on() -> bool {
    let Some(app) = crate::app() else {
        return DASHCAM_ON.with(std::cell::Cell::get);
    };
    let Ok(engine) = app.engine.try_borrow() else {
        return DASHCAM_ON.with(std::cell::Cell::get);
    };
    let key = (std::rc::Rc::as_ptr(&app) as usize, engine.settings().revision());
    if DASHCAM_SETTINGS_REV.with(std::cell::Cell::get) == Some(key) {
        return DASHCAM_ON.with(std::cell::Cell::get);
    }
    let value = engine.settings().boolean(SETTING, false);
    drop(engine);
    DASHCAM_SETTINGS_REV.with(|r| r.set(Some(key)));
    let prev = DASHCAM_ON.with(|on| on.replace(value));
    if prev != value {
        set_dashcam_prop(value);
    }
    value
}

thread_local! {
    static DASHCAM_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DASHCAM_SETTINGS_REV: std::cell::Cell<Option<(usize, u64)>> = const { std::cell::Cell::new(None) };
    static DASHCAM: std::cell::RefCell<Dashcam> = std::cell::RefCell::default();
    /// The flash events posted (or that would have been, with no Host), for
    /// the checks: the existing rules' and the unasked movement's alike.
    static FLASHES: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What a pane's transcript would draw now.
pub fn shot(pane: &str, shot: Shot) {
    if !on() {
        return;
    }
    DASHCAM.with(|d| d.borrow_mut().shot(pane, shot));
}

/// Something happened to a pane's transcript before its next frame.
pub fn event(pane: &str, what: &str) {
    if !on() {
        return;
    }
    DASHCAM.with(|d| d.borrow_mut().event(pane, what));
}

/// The user's own input that may resize `pane`'s chat (a key or edit in
/// its composer): a resize right after it is theirs (unasked.rs).
pub fn input(pane: &str) {
    event(pane, crate::unasked::INPUT);
}

/// The user's own input that may resize every chat: a pane divider dragged,
/// the text size or the window's scale changed.
pub fn input_all() {
    if !on() {
        return;
    }
    DASHCAM.with(|d| d.borrow_mut().input_all());
}

thread_local! {
    /// The window's size at the last frame.
    static WINDOW_SIZE: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// A frame is drawn (headless: was drawn; the real window: is about to be,
/// with everything that will be drawn settled). Cheap: a flash found is
/// written and posted a moment later, off the frame.
pub fn frame_drawn() {
    if !on() {
        // Off: nothing kept from before either; avoid reallocating when already empty.
        DASHCAM.with(|d| {
            let mut d = d.borrow_mut();
            if !d.rings.is_empty() || d.seen > 0 || !d.moved.is_empty() || !d.unasked.is_empty() {
                *d = Dashcam::default();
            }
        });
        return;
    }
    // The window's size changed: the user dragged its edge (the compositor
    // resizes it), so the chats resizing with it are theirs.
    if let Some(window) = crate::window() {
        let size = slint::ComponentHandle::window(&window).size();
        if WINDOW_SIZE.with(|last| last.replace((size.width, size.height))) != (size.width, size.height) {
            input_all();
        }
    }
    let (found, unasked) = DASHCAM.with(|d| {
        let mut d = d.borrow_mut();
        let found = d.drawn(crate::perf::now(), Instant::now());
        (found, std::mem::take(&mut d.unasked))
    });
    for (pane, found, held) in unasked {
        // Half a second later: the frames after it come along (the rest
        // of a shake, the rows settling).
        slint::Timer::single_shot(Duration::from_millis(500), move || {
            let (frames, (tally, open_score)) = DASHCAM.with(|d| {
                let d = d.borrow();
                (d.frames(&pane), d.motion(&pane))
            });
            let near: Vec<Frame> = frames.into_iter().filter(|f| f.at + Duration::from_secs(1) >= found.at).collect();
            let shake = if found.rule == "shake" { tally.as_ref() } else { None };
            eprintln!(
                "scroll-unasked {} pane={pane} rule={} step {:.1} reversals {} max-step {:.1} score {:.4} scope {} ({held} held back)",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f"),
                found.rule,
                found.step,
                shake.map_or(found.reversals, |t| t.reversals),
                shake.map_or(found.max_step, |t| t.max_step),
                if found.rule == "layout_shift" { found.score } else { open_score },
                found.scope,
            );
            let session = crate::app().map(|app| app.session_of(&pane)).unwrap_or_default();
            let mut posted = None;
            if let Some(app) = crate::app() {
                app.engine.borrow().report_chat_event(&session, "scroll_flash", "fault", |chat| {
                    let detail = unasked_detail(chat, &pane, &found, shake, open_score, &near, held);
                    posted = Some(detail.clone());
                    detail
                });
            }
            let detail = posted.unwrap_or_else(|| unasked_detail(&session, &pane, &found, shake, open_score, &near, held));
            FLASHES.with(|f| f.borrow_mut().push(detail));
        });
    }
    for (pane, flash, skipped) in found {
        // A moment later: the frames after the flash come along.
        slint::Timer::single_shot(Duration::from_millis(300), move || {
            let frames = DASHCAM.with(|d| d.borrow().frames(&pane));
            let clock = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
            for line in flash_lines(&pane, &flash, &frames, skipped, &clock) {
                eprintln!("{line}");
            }
            // A peer's chat goes to its own Host, under its session there.
            let session = crate::app().map(|app| app.session_of(&pane)).unwrap_or_default();
            let mut posted = None;
            if let Some(app) = crate::app() {
                app.engine.borrow().report_chat_event(&session, "scroll_flash", "warning", |chat| {
                    let detail = flash_detail(chat, &pane, &flash, &frames);
                    posted = Some(detail.clone());
                    detail
                });
            }
            let detail = posted.unwrap_or_else(|| flash_detail(&session, &pane, &flash, &frames));
            FLASHES.with(|f| f.borrow_mut().push(detail));
        });
    }
}

/// A pane's frames of the last three seconds (for the checks).
pub fn frames(pane: &str) -> Vec<Frame> {
    DASHCAM.with(|d| d.borrow().frames(pane))
}

/// Flashes found so far, recorded or not (for the checks).
pub fn flashes_seen() -> usize {
    DASHCAM.with(|d| d.borrow().seen)
}

/// Unasked movement found so far by rule (shift, shake, layout_shift),
/// reported or not (for the checks).
pub fn moved_seen(rule: &str) -> usize {
    DASHCAM.with(|d| d.borrow().moved.get(rule).copied().unwrap_or(0))
}

/// The flash events recorded so far (for the checks).
pub fn flashes() -> Vec<Value> {
    FLASHES.with(|f| f.borrow().clone())
}

thread_local! {
    /// Each pane's last drawn scroll (offset, content, viewport heights, px),
    /// kept whether or not the dashcam records, for the observe check.
    static VIEWS: std::cell::RefCell<HashMap<String, (f32, f32, f32)>> = std::cell::RefCell::new(HashMap::new());
}

/// A pane's transcript drew with this scroll.
pub fn view(pane: &str, offset: f32, content: f32, viewport: f32) {
    VIEWS.with(|v| {
        let mut map = v.borrow_mut();
        if let Some(entry) = map.get_mut(pane) {
            *entry = (offset, content, viewport);
        } else {
            map.insert(pane.to_owned(), (offset, content, viewport));
        }
    });
}

/// A pane's last drawn scroll: (offset, content, viewport) in px.
#[allow(dead_code)]
pub fn last_view(pane: &str) -> Option<(f32, f32, f32)> {
    VIEWS.with(|v| v.borrow().get(pane).copied())
}

#[cfg(test)]
mod tests;
