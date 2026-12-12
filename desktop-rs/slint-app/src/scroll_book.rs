//! The chat's row heights, one book per pane, so its scrollbar keeps its
//! size. Slint's ListView only lays out the rows on screen and takes the
//! chat's height as their average times the row count, so the thumb grew
//! and shrank as the reader scrolled past short and tall rows. Here every
//! row is measured off screen (the transcript lays out a batch at a time
//! with the very component it draws rows with) and kept by its id while the
//! row is unchanged; the transcript sizes and places its own thumb from the
//! sum.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, SharedString, VecModel};

use crate::{MeasureRow, MessageRow};

/// Rows laid out per batch, and the pause before the next look: measuring
/// stays a small share of each frame, even for a chat of heavy cards. Rows
/// that only changed (or whose layout did: the pane was resized) keep their
/// old height meanwhile and are measured a couple at a time.
const BATCH: usize = 8;
const CHANGED_BATCH: usize = 2;
const PAUSE: Duration = Duration::from_millis(33);
/// Adaptive throttling thresholds for heavy Markdown/card batches so
/// off-screen measuring on large transcripts never causes back-to-back GUI
/// stalls.
const FAST_BATCH: Duration = Duration::from_millis(24);
const SLOW_BATCH: Duration = Duration::from_millis(35);
const HEAVY_BATCH: Duration = Duration::from_millis(80);
const STALL_BATCH: Duration = Duration::from_millis(150);
const SLOW_PAUSE: Duration = Duration::from_millis(66);
const HEAVY_PAUSE: Duration = Duration::from_millis(100);
/// A row that changed is measured off screen only after this long: one on
/// screen has reported its drawn height by then.
const GRACE: Duration = Duration::from_millis(150);
/// A row's height before it is measured, while nothing is.
const GUESS: f32 = 120.0;
/// A batch whose reports have not all come by then is asked for again.
const LATE: Duration = Duration::from_secs(1);

thread_local! {
    /// The next look at the books, and the look that goes on while a batch
    /// is out (in case its reports never come).
    static SOON: slint::Timer = slint::Timer::default();
    static SOON_DELAY: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    static WATCH: slint::Timer = slint::Timer::default();
}

/// Has every pane's book brought up to its rows shortly (rows changed, or a
/// batch came back). The transcript lays out a batch when the window next
/// draws, so a redraw is asked for while rows remain.
pub fn measure_soon() {
    measure_soon_after(PAUSE);
}

/// Like [`measure_soon`], waiting at least `delay` before the next pass. If a
/// shorter timer is already armed (e.g. from a row's initial `init` report
/// before a heavy layout finished), extends it to `delay`. Stops `WATCH` so an
/// overdue watchdog timer cannot fire early and defeat the cooldown pause.
pub fn measure_soon_after(delay: Duration) {
    let delay = delay.max(PAUSE);
    SOON.with(|timer| {
        SOON_DELAY.with(|armed| {
            if !timer.running() || delay > armed.get() {
                WATCH.with(slint::Timer::stop);
                armed.set(delay);
                timer.start(slint::TimerMode::SingleShot, delay, look);
            }
        });
    });
}

fn look() {
    SOON.with(slint::Timer::stop);
    SOON_DELAY.with(|armed| armed.set(Duration::ZERO));
    let Some(app) = crate::app() else { return };
    if !app.measure_rows() {
        WATCH.with(slint::Timer::stop);
        return;
    }
    if let Some(window) = app.window.upgrade() {
        window.window().request_redraw();
    }
    WATCH.with(|timer| timer.start(slint::TimerMode::SingleShot, LATE / 4, look));
}

/// Snapshot of measured heights for a chat switched away from, so switching
/// back restores scrollbar geometry without re-measuring every row off screen.
pub struct SavedHeights {
    heights: HashMap<SharedString, (MessageRow, f32, u32, u64)>,
    width: f32,
    epoch: u32,
    rows_version: u64,
}

#[derive(Default)]
pub struct HeightBook {
    /// Row id → the row as it was measured, its height, the layout (`epoch`)
    /// it was measured in, and the `rows_version` when it was last verified
    /// equal. One measured for another row or layout stands in for its row
    /// until the row is measured again.
    heights: HashMap<SharedString, (MessageRow, f32, u32, u64)>,
    /// The chat's width, and its layout: the width or text size changed
    /// this many times.
    width: f32,
    epoch: u32,
    /// Monotonic counter bumped whenever the pane's `messages` model mutates
    /// so `shown()` and `update_if_dirty()` can verify unchanged rows in O(1)
    /// without cloning them.
    rows_version: u64,
    /// `rows_version` at which `row_ids` and `index` were last synchronized.
    synced_version: Option<u64>,
    /// Row ids in model order at `synced_version`, letting repeated batch
    /// updates skip cloning every `MessageRow` while `rows_version` is steady.
    row_ids: Vec<SharedString>,
    /// True when rows, layout, or measurements changed since the last clean pass.
    dirty: bool,
    /// Rows measured as they are now, and rows waiting, at the last update;
    /// when the rows waiting began to, and how long the last such pass took.
    known: usize,
    missing: usize,
    pass: Option<Instant>,
    last_pass: Option<Duration>,
    /// The batch out for measuring: its number, when it went, its rows,
    /// and those not reported yet.
    batch: i32,
    /// `rows_version` when the currently in-flight batch was snapshotted.
    asked_version: u64,
    sent: Option<Instant>,
    batch_elapsed: Option<Duration>,
    /// Adaptive unknown-row batch cap (`0` means full `BATCH`).
    batch_cap: usize,
    /// Adaptive cooldown pause after a batch (`Duration::ZERO` means `PAUSE`).
    pause: Duration,
    asked: HashMap<SharedString, MessageRow>,
    reported: HashSet<SharedString>,
    /// Row id → its index, as of the last update.
    index: HashMap<SharedString, usize>,
    /// Rows measured before they or the layout changed: since when, and
    /// how long such a row waits before it is measured off screen.
    stale: HashMap<SharedString, Instant>,
    grace: Duration,
    /// The rows the transcript measures (the batch out).
    pub measure: Rc<VecModel<MeasureRow>>,
    /// How far down the chat each row starts, and the chat's height last.
    pub before: Rc<VecModel<f32>>,
}

impl HeightBook {
    pub fn new() -> Self {
        Self { grace: GRACE, dirty: true, ..Self::default() }
    }

    /// Notes that the pane's `messages` model was mutated.
    pub fn mark_rows_changed(&mut self) {
        self.rows_version = self.rows_version.wrapping_add(1);
        self.dirty = true;
    }

    /// Updates the stored row snapshot for `row.id` in place without invalidating
    /// its height or marking the book dirty (used for fixed-height live elapsed
    /// ticks). Returns `false` if the row has no measured height yet.
    pub fn refresh_row_same_height(&mut self, row: &MessageRow) -> bool {
        if let Some((seen, _, epoch, ver)) = self.heights.get_mut(&row.id)
            && *epoch == self.epoch
            && !self.stale.contains_key(&row.id)
        {
            *seen = row.clone();
            *ver = self.rows_version;
            true
        } else {
            false
        }
    }

    /// Takes the measured height map for caching when switching away from a chat.
    pub fn take_saved(&mut self) -> SavedHeights {
        let saved = SavedHeights {
            heights: std::mem::take(&mut self.heights),
            width: self.width,
            epoch: self.epoch,
            rows_version: self.rows_version,
        };
        self.clear();
        saved
    }

    /// Restores a previously saved height map when switching back to a chat.
    pub fn restore_saved(&mut self, saved: SavedHeights) {
        self.heights = saved.heights;
        self.width = saved.width;
        self.epoch = saved.epoch;
        self.rows_version = saved.rows_version.wrapping_add(1);
        self.dirty = true;
        self.asked.clear();
        self.reported.clear();
        self.sent = None;
        self.batch_elapsed = None;
        self.batch_cap = 0;
        self.pause = Duration::ZERO;
        self.synced_version = None;
        self.row_ids.clear();
        self.stale.clear();
        self.index.clear();
        if self.measure.row_count() > 0 {
            self.measure.set_vec(Vec::new());
        }
    }

    /// The chat's width or text size changed: every row is measured again,
    /// its old height standing in meanwhile.
    pub fn relayout(&mut self) {
        self.epoch += 1;
        self.dirty = true;
        self.asked.clear();
        self.reported.clear();
        self.sent = None;
        self.batch_elapsed = None;
    }

    /// Forgets every height (another chat).
    pub fn clear(&mut self) {
        self.heights.clear();
        self.asked.clear();
        self.reported.clear();
        self.stale.clear();
        self.index.clear();
        self.row_ids.clear();
        self.synced_version = None;
        self.sent = None;
        self.batch_elapsed = None;
        self.batch_cap = 0;
        self.pause = Duration::ZERO;
        self.known = 0;
        self.missing = 0;
        self.rows_version = self.rows_version.wrapping_add(1);
        self.dirty = true;
        if self.measure.row_count() > 0 {
            self.measure.set_vec(Vec::new());
        }
    }

    /// Marks row `id` as needing a fresh height measurement (e.g. after an
    /// in-place nested `VecModel` mutation that kept its `ModelRc` handle),
    /// retaining its prior height as a fallback until re-measured.
    pub fn invalidate(&mut self, id: &str) {
        if let Some((_, _, epoch, _)) = self.heights.get_mut(id) {
            *epoch = epoch.wrapping_sub(1);
            self.dirty = true;
        }
    }

    /// A row measured off screen. A row reports as it is created, before
    /// the blocks inside it are, and again once they are laid out, all
    /// before the window draws: the last report of the batch's frame is
    /// the height, so the batch counts as done only on the next update.
    pub fn measured(&mut self, batch: i32, id: &str, height: f32, width: f32) {
        if batch != self.batch {
            return;
        }
        self.at_width(width);
        let Some(row) = self.asked.get(id) else { return };
        self.heights.insert(row.id.clone(), (row.clone(), height, self.epoch, self.asked_version));
        if self.asked_version != self.rows_version {
            // Rows mutated while this batch was in flight: force one full
            // verification scan so changed rows are re-measured and deleted
            // rows are pruned rather than reusing the stale snapshot height.
            self.synced_version = None;
        }
        self.reported.insert(row.id.clone());
        if self.reported.len() >= self.asked.len()
            && let Some(sent) = self.sent
        {
            self.batch_elapsed = Some(sent.elapsed());
        }
        self.dirty = true;
    }

    /// Suggested pause before scheduling the next off-screen measurement batch.
    pub fn next_pause(&self) -> Duration {
        let from_elapsed = self.batch_elapsed.map_or(PAUSE, pause_for_elapsed);
        self.pause.max(from_elapsed).max(PAUSE)
    }

    fn effective_batch_cap(&self) -> usize {
        if self.batch_cap == 0 { BATCH } else { self.batch_cap.clamp(1, BATCH) }
    }

    fn adapt_batch(&mut self, elapsed: Duration) {
        let current = self.effective_batch_cap();
        let (next_cap, next_pause) = adapt_batch_params(current, elapsed);
        self.batch_cap = next_cap;
        self.pause = next_pause;
    }

    /// A row drawn in the chat at `height`: true when that is news (it
    /// differs from what the book holds for the row as it is now).
    pub fn shown(&mut self, rows: &VecModel<MessageRow>, id: &str, height: f32, width: f32) -> bool {
        if height <= 0.0 {
            return false;
        }
        self.at_width(width);
        // Fast path during scrolling: when `rows` has not changed since this
        // row's height was verified at the current width & epoch and its drawn
        // height matches within 0.5 px, return in O(1) without cloning the row.
        if !self.stale.contains_key(id)
            && self
                .heights
                .get(id)
                .is_some_and(|(_, h, epoch, ver)| *epoch == self.epoch && *ver == self.rows_version && (h - height).abs() < 0.5)
        {
            return false;
        }
        let Some(row) = self.index.get(id).and_then(|&i| rows.row_data(i)).filter(|r| r.id == id) else { return false };
        if let Some((seen, h, epoch, ver)) = self.heights.get_mut(id)
            && *seen == row
            && *epoch == self.epoch
            && (*h - height).abs() < 0.5
        {
            *ver = self.rows_version;
            return false;
        }
        self.heights.insert(row.id.clone(), (row, height, self.epoch, self.rows_version));
        self.dirty = true;
        true
    }

    fn at_width(&mut self, width: f32) {
        if (width - self.width).abs() >= 0.5 {
            self.width = width;
            self.epoch += 1;
            self.dirty = true;
        }
    }

    /// Brings the book up to `rows` only when rows, layout, or measurements
    /// changed since the last complete pass (O(1) no-op for clean panes).
    pub fn update_if_dirty(&mut self, rows: &VecModel<MessageRow>) -> bool {
        if !self.dirty && self.missing == 0 && self.asked.is_empty() && self.before.row_count() == rows.row_count() + 1 {
            return false;
        }
        self.update_inner(rows, true)
    }

    /// Brings the book up to `rows`: publishes where each row starts (a row
    /// not measured as it is now counts as its old height, or else as the
    /// average of those measured) and, when no batch is out, sends the next
    /// rows to measure, the latest first. True while rows remain to be
    /// measured.
    #[cfg(test)]
    pub fn update(&mut self, rows: &VecModel<MessageRow>) -> bool {
        self.update_inner(rows, false)
    }

    fn update_inner(&mut self, rows: &VecModel<MessageRow>, trust_version: bool) -> bool {
        let count = rows.row_count();
        let mut heights: Vec<Height> = Vec::with_capacity(count);
        let mut missing = Vec::new();
        let mut unknown = 0;
        let mut waiting = 0;
        let now = Instant::now();
        let mut stale = HashMap::new();
        let reuse_ids = trust_version && self.synced_version == Some(self.rows_version) && self.row_ids.len() == count;
        if reuse_ids {
            // Fast path: `rows` did not mutate since the last scan, so skip
            // cloning every `MessageRow` and rebuilding `self.index`.
            for (i, id) in self.row_ids.iter().enumerate() {
                match self.heights.get(id) {
                    Some((_, height, epoch, ver)) if *epoch == self.epoch && *ver == self.rows_version => {
                        heights.push(Height::Measured(*height));
                    }
                    Some((_, height, _, _)) => {
                        heights.push(Height::Was(*height));
                        let since = *self.stale.get(id).unwrap_or(&now);
                        stale.insert(id.clone(), since);
                        if now.duration_since(since) >= self.grace {
                            missing.push(i);
                        } else {
                            waiting += 1;
                        }
                    }
                    None => {
                        heights.push(Height::Unknown);
                        missing.push(i);
                        unknown += 1;
                    }
                }
            }
        } else {
            self.index.clear();
            self.row_ids.clear();
            self.row_ids.reserve(count);
            for i in 0..count {
                let Some(row) = rows.row_data(i) else { continue };
                match self.heights.get_mut(&row.id) {
                    Some((seen, height, epoch, ver)) if *seen == row && *epoch == self.epoch => {
                        *ver = self.rows_version;
                        heights.push(Height::Measured(*height));
                    }
                    Some((_, height, _, _)) => {
                        heights.push(Height::Was(*height));
                        let since = *self.stale.get(&row.id).unwrap_or(&now);
                        stale.insert(row.id.clone(), since);
                        if now.duration_since(since) >= self.grace {
                            missing.push(i);
                        } else {
                            waiting += 1;
                        }
                    }
                    None => {
                        heights.push(Height::Unknown);
                        missing.push(i);
                        unknown += 1;
                    }
                }
                self.index.insert(row.id.clone(), i);
                self.row_ids.push(row.id);
            }
            self.synced_version = Some(self.rows_version);
            if self.heights.len() > heights.len().saturating_sub(unknown) {
                let index = &self.index;
                self.heights.retain(|id, _| index.contains_key(id));
            }
        }
        self.stale = stale;
        (self.known, self.missing) = (heights.len() - missing.len() - waiting, missing.len() + waiting);
        match (self.missing, self.pass) {
            (0, Some(started)) => (self.pass, self.last_pass) = (None, Some(started.elapsed())),
            (n, None) if n > 0 => self.pass = Some(now),
            _ => {}
        }
        let before = starts(&heights);
        crate::model_sync::sync_vec_model(&self.before, before);
        if self.reported.len() < self.asked.len() && self.sent.is_some_and(|sent| sent.elapsed() < LATE) {
            self.dirty = true;
            return true;
        }
        if let Some(elapsed) = self.batch_elapsed.take() {
            self.adapt_batch(elapsed);
        }
        if missing.is_empty() {
            self.asked.clear();
            self.reported.clear();
            self.sent = None;
            if self.measure.row_count() > 0 {
                self.measure.set_vec(Vec::new());
            }
            // Changed rows wait out their grace (or their drawn report).
            self.dirty = waiting > 0;
            return waiting > 0;
        }
        self.batch += 1;
        let size = if unknown > 0 { self.effective_batch_cap() } else { CHANGED_BATCH.min(self.effective_batch_cap()) };
        let batch: Vec<MessageRow> = missing.iter().rev().take(size).filter_map(|&i| rows.row_data(i)).collect();
        self.asked = batch.iter().map(|row| (row.id.clone(), row.clone())).collect();
        self.asked_version = self.rows_version;
        self.reported.clear();
        self.sent = Some(Instant::now());
        self.batch_elapsed = None;
        self.measure.set_vec(batch.into_iter().map(|row| MeasureRow { row, batch: self.batch }).collect::<Vec<_>>());
        self.dirty = true;
        true
    }

    /// The row `y` px down the chat falls on.
    pub fn row_at(&self, y: f32) -> usize {
        let len = self.before.row_count();
        let rows = len.saturating_sub(1);
        let (mut lo, mut hi) = (0usize, len);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.before.row_data(mid).is_some_and(|start| start <= y) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.saturating_sub(1).min(rows.saturating_sub(1))
    }

    /// The height the book holds for row `id` (for the checks).
    pub fn height(&self, id: &str) -> Option<f32> {
        self.heights.get(id).map(|(_, h, _, _)| *h)
    }

    /// Rows measured as they are now, and rows waiting to be, at the last
    /// update (for the checks).
    pub fn progress(&self) -> (usize, usize) {
        (self.known, self.missing)
    }

    /// How long the last pass took to measure every row waiting (for the
    /// checks).
    pub fn last_pass(&self) -> Option<Duration> {
        self.last_pass
    }
}

/// Computes the next batch size and cooldown pause from how long the last
/// batch took to lay out off screen.
fn adapt_batch_params(current: usize, elapsed: Duration) -> (usize, Duration) {
    let current = current.clamp(1, BATCH);
    if elapsed >= STALL_BATCH {
        (1, HEAVY_PAUSE)
    } else if elapsed >= HEAVY_BATCH {
        ((current / 2).max(1), HEAVY_PAUSE)
    } else if elapsed >= SLOW_BATCH {
        ((current / 2).max(1), SLOW_PAUSE)
    } else if elapsed < FAST_BATCH {
        ((current * 2).min(BATCH), PAUSE)
    } else {
        (current, PAUSE)
    }
}

fn pause_for_elapsed(elapsed: Duration) -> Duration {
    if elapsed >= HEAVY_BATCH {
        HEAVY_PAUSE
    } else if elapsed >= SLOW_BATCH {
        SLOW_PAUSE
    } else {
        PAUSE
    }
}

/// A row's height as the book knows it.
#[derive(Clone, Copy)]
enum Height {
    Measured(f32),
    /// Measured before the row or the layout changed.
    Was(f32),
    Unknown,
}

/// Where each row starts, and the chat's height last: a row never measured
/// counts as the average of those measured.
fn starts(heights: &[Height]) -> Vec<f32> {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for h in heights {
        if let Height::Measured(v) = h {
            sum += *v;
            count += 1;
        }
    }
    let guess = if count == 0 { GUESS } else { sum / count as f32 };
    let mut y = 0.0;
    let mut starts = Vec::with_capacity(heights.len() + 1);
    starts.push(0.0);
    for height in heights {
        y += match height {
            Height::Measured(h) | Height::Was(h) => *h,
            Height::Unknown => guess,
        };
        starts.push(y);
    }
    starts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> MessageRow {
        MessageRow { id: id.into(), ..MessageRow::default() }
    }

    fn rows(count: usize) -> Rc<VecModel<MessageRow>> {
        Rc::new(VecModel::from((0..count).map(|i| row(&format!("r{i}"))).collect::<Vec<_>>()))
    }

    /// Measures every batch the book sends at `height(id)`, as the
    /// transcript does, until nothing is left.
    fn measure_all(book: &mut HeightBook, rows: &VecModel<MessageRow>, height: impl Fn(&str) -> f32) -> usize {
        let mut batches = 0;
        while book.update(rows) {
            let sent: Vec<MeasureRow> = book.measure.iter().collect();
            assert!(!sent.is_empty() && sent.len() <= BATCH, "a batch of up to {BATCH} rows: {}", sent.len());
            assert!(sent.iter().all(|m| book.height(&m.row.id).is_none()) || sent.len() <= CHANGED_BATCH, "rows that only changed go a couple at a time");
            // A row reports as it is created, then laid out.
            for m in sent {
                book.measured(m.batch, &m.row.id, 14.0, 800.0);
                book.measured(m.batch, &m.row.id, height(&m.row.id), 800.0);
            }
            batches += 1;
            assert!(batches < 100, "the book finishes");
        }
        batches
    }

    /// Every row is measured, the latest first, and the chat's height is
    /// their sum, whatever order the rows were drawn in.
    #[test]
    fn the_chat_is_as_tall_as_its_measured_rows() {
        let model = rows(40);
        let mut book = HeightBook::default();
        book.update(&model);
        let first: Vec<SharedString> = book.measure.iter().map(|m| m.row.id).collect();
        assert_eq!(first.first().map(|s| s.as_str()), Some("r39"), "the latest rows are measured first");
        let height = |id: &str| 50.0 + id[1..].parse::<f32>().unwrap_or(0.0);
        assert_eq!(measure_all(&mut book, &model, height), 5);
        let before: Vec<f32> = book.before.iter().collect();
        assert_eq!(before.len(), 41);
        let total: f32 = (0..40).map(|i| 50.0 + i as f32).sum();
        assert_eq!(before[40], total);
        assert_eq!(before[1], 50.0);
        assert!(!book.update(&model));
        assert_eq!(book.progress(), (40, 0));
    }

    /// A row that changes is measured again; the others keep their heights.
    #[test]
    fn a_changed_row_is_measured_again() {
        let model = rows(20);
        let mut book = HeightBook::default();
        measure_all(&mut book, &model, |_| 100.0);
        model.set_row_data(5, MessageRow { stamp: "12:00".into(), ..row("r5") });
        assert!(book.update(&model), "the changed row goes out");
        let sent: Vec<SharedString> = book.measure.iter().map(|m| m.row.id).collect();
        assert_eq!(sent, vec![SharedString::from("r5")]);
        measure_all(&mut book, &model, |id| if id == "r5" { 300.0 } else { 100.0 });
        assert_eq!(book.before.row_data(20), Some(19.0 * 100.0 + 300.0));
    }

    /// A changed row waits a moment before it is laid out off screen: on
    /// screen, it reports its drawn height first.
    #[test]
    fn a_changed_row_on_screen_reports_itself() {
        let model = rows(20);
        let mut book = HeightBook::new();
        measure_all(&mut book, &model, |_| 100.0);
        model.set_row_data(5, MessageRow { stamp: "12:00".into(), ..row("r5") });
        assert!(book.update(&model), "the changed row waits");
        assert_eq!(book.measure.row_count(), 0, "nothing is laid out off screen yet");
        assert_eq!(book.progress(), (19, 1));
        assert!(book.shown(&model, "r5", 250.0, 800.0));
        assert!(!book.update(&model));
        assert_eq!(book.before.row_data(20), Some(19.0 * 100.0 + 250.0));
    }

    /// Rows not measured yet count as the average of those that are, and a
    /// late report from an old batch is ignored.
    #[test]
    fn unmeasured_rows_count_as_the_average() {
        let model = rows(32);
        let mut book = HeightBook::default();
        book.update(&model);
        let sent: Vec<MeasureRow> = book.measure.iter().collect();
        for m in &sent {
            book.measured(m.batch, &m.row.id, 200.0, 800.0);
        }
        book.measured(sent[0].batch - 1, "r0", 5.0, 800.0);
        book.update(&model);
        assert_eq!(book.before.row_data(32), Some(32.0 * 200.0), "an old batch's report is ignored");
    }

    /// Another width measures everything again; meanwhile each row keeps
    /// its old height, so the chat's height holds.
    #[test]
    fn another_width_measures_again() {
        let model = rows(10);
        let mut book = HeightBook::default();
        measure_all(&mut book, &model, |_| 100.0);
        assert!(book.shown(&model, "r3", 100.0, 900.0), "a row drawn at another width is news");
        assert!(book.update(&model), "the rest are measured again");
        assert_eq!(book.progress(), (1, 9));
        assert_eq!(book.before.row_data(10), Some(1000.0), "old heights stand in");
        book.relayout();
        assert!(book.update(&model));
        assert_eq!(book.progress(), (0, 10), "a new text size measures every row again");
        assert_eq!(book.before.row_data(10), Some(1000.0));
    }

    #[test]
    fn row_at_finds_the_row_a_distance_falls_on() {
        let model = rows(4);
        let mut book = HeightBook::default();
        measure_all(&mut book, &model, |id| if id == "r1" { 300.0 } else { 100.0 });
        assert_eq!(book.row_at(0.0), 0);
        assert_eq!(book.row_at(99.0), 0);
        assert_eq!(book.row_at(100.0), 1);
        assert_eq!(book.row_at(399.0), 1);
        assert_eq!(book.row_at(400.0), 2);
        assert_eq!(book.row_at(10_000.0), 3);
        assert_eq!(book.row_at(-5.0), 0);
    }

    #[test]
    fn invalidate_marks_row_stale_while_preserving_prior_height() {
        let model = rows(5);
        let mut book = HeightBook::default();
        measure_all(&mut book, &model, |_| 100.0);
        assert_eq!(book.before.row_data(5), Some(500.0));
        book.invalidate("r2");
        assert!(book.update(&model), "invalidated row schedules re-measurement");
        assert_eq!(book.before.row_data(5), Some(500.0), "prior height stands in until re-measured");
        let sent: Vec<SharedString> = book.measure.iter().map(|m| m.row.id).collect();
        assert_eq!(sent, vec![SharedString::from("r2")]);
        measure_all(&mut book, &model, |id| if id == "r2" { 220.0 } else { 100.0 });
        assert_eq!(book.before.row_data(5), Some(620.0));
    }

    #[test]
    fn update_if_dirty_skips_clean_book_and_shown_fast_path_recognises_unchanged_rows() {
        let model = rows(8);
        let mut book = HeightBook::new();
        measure_all(&mut book, &model, |_| 100.0);
        assert!(!book.update_if_dirty(&model), "clean book is an O(1) no-op");
        assert!(!book.shown(&model, "r3", 100.0, 800.0), "unchanged drawn height hits O(1) fast path");
        assert!(book.shown(&model, "r3", 140.0, 800.0), "drawn height change marks dirty");
        assert!(!book.update_if_dirty(&model));
        assert_eq!(book.before.row_data(8), Some(7.0 * 100.0 + 140.0));
    }

    #[test]
    fn refresh_row_same_height_keeps_clean_book_without_remeasuring() {
        let model = rows(4);
        let mut book = HeightBook::new();
        measure_all(&mut book, &model, |_| 100.0);
        let mut ticked = model.row_data(3).unwrap();
        ticked.live.meta = "0:05".into();
        model.set_row_data(3, ticked.clone());
        assert!(book.refresh_row_same_height(&ticked));
        assert!(!book.update_if_dirty(&model), "same-height live tick does not re-measure");
        assert!(!book.update(&model), "full update agrees the refreshed row is still current");
    }

    #[test]
    fn saved_heights_restore_scrollbar_without_remeasuring() {
        let model = rows(12);
        let mut book = HeightBook::new();
        measure_all(&mut book, &model, |_| 90.0);
        let saved = book.take_saved();
        assert_eq!(book.progress(), (0, 0));
        book.restore_saved(saved);
        assert!(!book.update_if_dirty(&model), "restored heights match all rows immediately");
        assert_eq!(book.progress(), (12, 0));
        assert_eq!(book.before.row_data(12), Some(12.0 * 90.0));
        assert_eq!(book.measure.row_count(), 0);
    }

    #[test]
    fn adaptive_batch_shrinks_on_heavy_layouts_and_recovers_when_fast() {
        assert_eq!(adapt_batch_params(8, Duration::from_millis(220)), (1, HEAVY_PAUSE));
        assert_eq!(adapt_batch_params(8, Duration::from_millis(90)), (4, HEAVY_PAUSE));
        assert_eq!(adapt_batch_params(4, Duration::from_millis(45)), (2, SLOW_PAUSE));
        assert_eq!(adapt_batch_params(1, Duration::from_millis(8)), (2, PAUSE));
        assert_eq!(adapt_batch_params(2, Duration::from_millis(8)), (4, PAUSE));
        assert_eq!(adapt_batch_params(4, Duration::from_millis(8)), (8, PAUSE));
        assert_eq!(adapt_batch_params(8, Duration::from_millis(8)), (8, PAUSE));
    }

    #[test]
    fn update_if_dirty_measures_multiple_batches_via_cached_ids_without_rescan() {
        let model = rows(24);
        let mut book = HeightBook::new();
        let mut batches = 0;
        while book.update_if_dirty(&model) {
            let sent: Vec<MeasureRow> = book.measure.iter().collect();
            for m in sent {
                book.measured(m.batch, &m.row.id, 75.0, 800.0);
            }
            batches += 1;
            assert!(batches < 20);
        }
        assert_eq!(book.progress(), (24, 0));
        assert_eq!(book.before.row_data(24), Some(24.0 * 75.0));
    }

    #[test]
    fn mutation_while_batch_in_flight_is_not_stamped_with_new_version() {
        let model = rows(4);
        let mut book = HeightBook::default();
        assert!(book.update_if_dirty(&model));
        let sent: Vec<MeasureRow> = book.measure.iter().collect();
        // Mutate r2 while the batch is in flight and notify the book.
        model.set_row_data(2, MessageRow { stamp: "12:01".into(), ..row("r2") });
        book.mark_rows_changed();
        assert!(book.update_if_dirty(&model), "intermediate update while batch still in flight");
        // Now the old batch finishes reporting with r2's pre-mutation height.
        for m in &sent {
            book.measured(m.batch, &m.row.id, 60.0, 800.0);
        }
        // Next update must detect r2 changed and re-measure it (not treat 60.0 as current).
        assert!(book.update_if_dirty(&model));
        let remeasure: Vec<SharedString> = book.measure.iter().map(|m| m.row.id).collect();
        assert_eq!(remeasure, vec![SharedString::from("r2")]);
        for m in book.measure.iter().collect::<Vec<_>>() {
            book.measured(m.batch, &m.row.id, 180.0, 800.0);
        }
        assert!(!book.update_if_dirty(&model));
        assert_eq!(book.before.row_data(4), Some(3.0 * 60.0 + 180.0));
    }
}
