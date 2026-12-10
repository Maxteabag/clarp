//! Unasked movement in a chat (the rule every Clarp app shares): rows the
//! reader sees move while nobody scrolls. From two drawn frames of the
//! dashcam (scroll_journal.rs) it measures how far the visible rows moved,
//! and over a pane's frames it finds three things:
//!
//! - **shift**: rows moved 2 px or more in one frame nobody asked for;
//! - **shake**: two or more reversals of such movement within 500 ms, each
//!   step 2 px or more, as one event;
//! - **layout_shift**: a score summed over those frames of (the share of
//!   the viewport the moved rows cover) × (distance / viewport height), per
//!   chat opened and per minute, sent alone once it reaches 0.02.
//!
//! A frame is asked for while the reader scrolls (wheel, touchpad, bar,
//! keys, a fling settling) or a move they asked for runs (jump to the
//! latest, a seek, a search hit or link revealed, an older page), and
//! for 0.15 s after a resize that came within 0.4 s of the user's own input
//! (the window or a divider dragged, the text size changed, typing in the
//! composer); a resize the app made by itself is movement like any other. One
//! movement is expected: while the chat follows its end, new content at
//! the end slides the rows up, once, to the end. It does not count as a
//! shift or toward the score, but its steps count toward a shake, so a
//! slide that turns back is one. The slide that ends following, with a new
//! reply's first line at the top (`follow-stop`: the reply goes on growing
//! below a view that holds still), is that slide too.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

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
    pub fn range(&self) -> f32 {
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
    pub fn distance(&self, other: &Shot) -> f32 {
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


/// Movement under this (px) is not a shift and not a shake's step.
pub const STEP: f32 = 2.0;
/// The reversals of a shake fall within this time.
pub const SHAKE_WITHIN: Duration = Duration::from_millis(500);
/// A shake: at least this many reversals.
pub const REVERSALS: u32 = 2;
/// The layout score sent on its own at this.
pub const SCORE: f32 = 0.02;
/// The score's window while a chat stays open.
pub const MINUTE: Duration = Duration::from_secs(60);
/// At most one report per rule in this time, across windows.
pub const REPORT_EVERY: Duration = Duration::from_secs(60);

/// What moved between two frames nobody asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// The largest move of a visible row (px; up is negative).
    pub dy: f32,
    /// The share of the viewport the moved rows cover, before and after.
    pub fraction: f32,
    /// False for the follow-the-end slide: no shift, no score.
    pub counted: bool,
}

/// A move someone asked for: the reader's own scroll and keys, a fling
/// settling, a seek, a search hit or link revealed, an older page, the
/// jump to the latest.
pub fn asked(event: &str) -> bool {
    ["reader", "key:", "vim:", "bar:", "seek", "reveal", "load-older", "jump-latest"].iter().any(|p| event.starts_with(p))
}

/// The user's own input that may resize a chat: the window's size
/// changing under their drag, a pane divider dragged, the text size
/// changed, a key or edit in the composer (which grows with it).
pub const INPUT: &str = "input";

/// A resize is the user's when their input came this long before it (or
/// in the same frame); any other resize that moves the rows counts.
pub const AFTER_INPUT: Duration = Duration::from_millis(400);

/// After the user's resize, the rows settle for a moment: frames within
/// this of it are asked for too.
pub const AFTER_RESIZE: Duration = Duration::from_millis(150);

/// After the reader's own scroll (or a move they asked for) the list keeps
/// settling a moment: frames within this of the last asked one are theirs too.
pub const AFTER_ASKED: Duration = Duration::from_millis(350);

/// The chat's height changed between two frames.
fn resized(a: &Shot, b: &Shot) -> bool {
    (a.viewport - b.viewport).abs() >= 0.5
}

/// The chat was resized in `after`: its height changed, or its width or
/// text size did (the list lays its rows out again).
pub fn resize(before: &Frame, after: &Frame) -> bool {
    resized(&before.shot, &after.shot) || after.events.iter().any(|e| e == "resize")
}

fn at_end(s: &Shot) -> bool {
    s.content <= s.viewport || (s.offset - (s.viewport - s.content)).abs() <= 1.0
}

/// The span a row covered before and after, within the viewport, as a
/// share of it.
fn cover(viewport: f32, before: (f32, f32), after: (f32, f32)) -> f32 {
    let lo = before.0.min(after.0).max(0.0);
    let hi = (before.0 + before.1).max(after.0 + after.1).min(viewport);
    ((hi - lo) / viewport).clamp(0.0, 1.0)
}

/// How the visible rows moved from `before` to `after`, if the frame was
/// not asked for and anything moved half a px or more. The rows measured
/// are the one across the top and the one across the bottom, where each
/// was drawn in both frames; without either (the frame shows other rows),
/// the offset's change, but only while the rows and the content height
/// hold: the offset is in the list's estimate of its rows' heights, which
/// changes as rows come and are drawn (the offset moves, the view does not).
pub fn movement(before: &Frame, after: &Frame) -> Option<Step> {
    let (a, b) = (&before.shot, &after.shot);
    if a.viewport < 1.0 || b.viewport < 1.0 || after.events.iter().any(|e| asked(e) || e.starts_with("reset:")) {
        return None;
    }
    let viewport = b.viewport;
    let mut moved: Vec<(f32, f32)> = Vec::new();
    let mut anchors = 0;
    // The end stayed put under a message row: rows moving above it are not
    // the follow slide (a message growing above another message counts).
    let mut held_by_message = false;
    if !a.top.is_empty() && a.top == b.top {
        anchors += 1;
        let dy = b.top_y - a.top_y;
        if dy.abs() >= 0.5 {
            moved.push((dy, cover(viewport, (a.top_y, a.top_h), (b.top_y, b.top_h))));
        }
    }
    if !a.bottom.is_empty() && a.bottom == b.bottom && b.bottom != b.top {
        anchors += 1;
        let dy = b.bottom_y - a.bottom_y;
        if dy.abs() >= 0.5 {
            moved.push((dy, cover(viewport, (a.bottom_y, a.bottom_h), (b.bottom_y, b.bottom_h))));
        } else if !b.bottom_trailing {
            held_by_message = true;
        }
    }
    // No row on screen in both frames: the offset's change is the movement,
    // but only while the rows and the content height held. On this list the
    // offset is in estimated row heights: when a row lands or a height
    // changes, its move is the estimate's, not the reader's view (CI showed
    // false shifts and a false shake in a settled, following chat).
    let same_rows = a.rows == b.rows && (a.content - b.content).abs() < 0.5;
    if anchors == 0 && same_rows && !after.events.iter().any(|e| e == "estimate") {
        let dy = b.offset - a.offset;
        if dy.abs() >= 0.5 {
            moved.push((dy, 1.0));
        }
    }
    let &(dy, _) = moved.iter().max_by(|x, y| x.0.abs().total_cmp(&y.0.abs()))?;
    // Both ends moved the same way: every row between them did too.
    let fraction = if moved.len() == 2 && moved[0].0.signum() == moved[1].0.signum() { 1.0 } else { moved.iter().map(|m| m.1).sum::<f32>().min(1.0) };
    // The follow slide: following, every moved row went up, and the view is
    // at the end it was not at before, or something arrived there (a row,
    // a row's new height, a live update; the content height is the list's
    // estimate and may even shrink as a row lands).
    let arrived = b.rows > a.rows
        || b.content > a.content + 0.5
        || after.events.iter().any(|e| e == "height" || e == "live" || (e.starts_with("rows ") && !e.contains(" +0 ~0")));
    // Or the slide that stopped following at a new reply's first line.
    let stopped = a.follow && after.events.iter().any(|e| e == "follow-stop");
    let slide = !held_by_message
        && moved.iter().all(|m| m.0 < 0.0)
        && (stopped || (b.follow && at_end(b) && (!at_end(a) || arrived || (anchors == 0 && a.follow))));
    Some(Step { dy, fraction, counted: !slide })
}

/// The layout score of one step: share covered × distance / viewport.
pub fn score(step: &Step, viewport: f32) -> f32 {
    if !step.counted || viewport < 1.0 { 0.0 } else { step.fraction * step.dy.abs() / viewport }
}

/// One finding: `rule` shift, shake or layout_shift, at the frame drawn at
/// `at`.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub rule: &'static str,
    pub at: Duration,
    /// shift: the step (px, up negative).
    pub step: f32,
    /// shake: reversals so far and the largest step (px).
    pub reversals: u32,
    pub max_step: f32,
    /// layout_shift: the score, and over what (`open` or `minute`).
    pub score: f32,
    pub scope: &'static str,
}

impl Found {
    fn new(rule: &'static str, at: Duration) -> Self {
        Found { rule, at, step: 0.0, reversals: 0, max_step: 0.0, score: 0.0, scope: "" }
    }
}

/// A shake under way: its reversals and largest step so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tally {
    pub reversals: u32,
    pub max_step: f32,
}

/// One pane's movement: the steps of the last half second, the shake under
/// way and the scores.
#[derive(Debug, Default)]
pub struct Motion {
    /// (when, direction, size) of each step of 2 px or more.
    steps: VecDeque<(Duration, f32, f32)>,
    /// The shake under way (reported once), until it is still for 500 ms.
    pub shake: Option<Tally>,
    open_score: f32,
    open_sent: bool,
    minute: Option<(Duration, f32, bool)>,
    /// When the user's input last came (a frame with an `input` event).
    input: Option<Duration>,
    /// The user's resize asks for movement until then.
    resized_until: Option<Duration>,
    /// The reader's own scroll (or a move they asked for) asks for the
    /// settling after it until then.
    asked_until: Option<Duration>,
}

impl Motion {
    /// A frame was drawn: what it ends or starts.
    pub fn frame(&mut self, before: &Frame, after: &Frame) -> Vec<Found> {
        let mut found = Vec::new();
        if after.events.iter().any(|e| e.starts_with("reset:")) {
            // Another chat (or every row again): a new open.
            *self = Motion { minute: self.minute.take(), input: self.input, resized_until: self.resized_until, asked_until: self.asked_until, ..Motion::default() };
        }
        if after.events.iter().any(|e| e == INPUT) {
            self.input = Some(after.at);
        }
        // A resize right after the user's input is theirs; any other (a
        // side pane, an overlay or a banner opening, the composer growing
        // with a restored draft) is movement like any other.
        if resize(before, after) && self.input.is_some_and(|input| after.at.saturating_sub(input) <= AFTER_INPUT) {
            self.resized_until = Some(after.at + AFTER_RESIZE);
        }
        if after.events.iter().any(|e| asked(e)) {
            self.asked_until = Some(after.at + AFTER_ASKED);
        }
        let settling = self.asked_until.is_some_and(|until| after.at <= until);
        if after.events.iter().any(|e| asked(e)) || settling || self.resized_until.is_some_and(|until| after.at <= until) {
            self.steps.clear();
            self.shake = None;
            if settling || self.resized_until.is_some_and(|until| after.at <= until) {
                return found;
            }
        }
        while self.steps.front().is_some_and(|s| after.at.saturating_sub(s.0) > SHAKE_WITHIN) {
            self.steps.pop_front();
        }
        if self.steps.is_empty() {
            self.shake = None;
        }
        let Some(step) = movement(before, after) else { return found };
        if step.counted && step.dy.abs() >= STEP {
            found.push(Found { step: step.dy, ..Found::new("shift", after.at) });
        }
        if step.dy.abs() >= STEP {
            let direction = step.dy.signum();
            let turned = self.steps.back().is_some_and(|s| s.1 != direction);
            self.steps.push_back((after.at, direction, step.dy.abs()));
            let reversals = self.steps.iter().zip(self.steps.iter().skip(1)).filter(|(x, y)| x.1 != y.1).count() as u32;
            let max_step = self.steps.iter().map(|s| s.2).fold(0.0, f32::max);
            if let Some(tally) = &mut self.shake {
                if turned {
                    tally.reversals += 1;
                }
                tally.max_step = tally.max_step.max(step.dy.abs());
            } else if reversals >= REVERSALS {
                self.shake = Some(Tally { reversals, max_step });
                found.push(Found { reversals, max_step, ..Found::new("shake", after.at) });
            }
        }
        let gained = score(&step, after.shot.viewport);
        if gained > 0.0 {
            self.open_score += gained;
            let minute = self.minute.get_or_insert((after.at, 0.0, false));
            if after.at.saturating_sub(minute.0) >= MINUTE {
                *minute = (after.at, 0.0, false);
            }
            minute.1 += gained;
            if !self.open_sent && self.open_score >= SCORE {
                self.open_sent = true;
                found.push(Found { score: self.open_score, scope: "open", ..Found::new("layout_shift", after.at) });
            } else if !minute.2 && minute.1 >= SCORE {
                minute.2 = true;
                found.push(Found { score: minute.1, scope: "minute", ..Found::new("layout_shift", after.at) });
            }
            if minute.1 >= SCORE {
                minute.2 = true;
            }
        }
        found
    }

    /// The score of the chat since it was opened.
    pub fn open_score(&self) -> f32 {
        self.open_score
    }
}

/// At most one report per rule per `REPORT_EVERY`, across every window;
/// those held back are counted for the next.
#[derive(Debug, Default)]
pub struct Limit {
    last: HashMap<&'static str, (Instant, u32)>,
}

impl Limit {
    /// Whether `rule` may be reported at `now`, and how many were held
    /// back since the last.
    pub fn allow(&mut self, rule: &'static str, now: Instant) -> Option<u32> {
        match self.last.entry(rule) {
            Entry::Vacant(vacant) => {
                vacant.insert((now, 0));
                Some(0)
            }
            Entry::Occupied(mut occupied) => {
                let (at, held) = occupied.get_mut();
                if now.duration_since(*at) < REPORT_EVERY {
                    *held += 1;
                    None
                } else {
                    *at = now;
                    Some(std::mem::take(held))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
