//! Pure, toolkit-free Explorer keyboard cursor tracking and live-preview
//! debouncing (`clarp-presenter`).
//!
//! Holding Down/Up in a large Explorer roster previously cloned every row into
//! a `Vec<String>` and synchronously switched conversations on every repeat
//! tick (~30–60 Hz). [`ExplorerCursor`] resolves and steps the cursor index in
//! amortized O(1) without allocating a session list, and
//! [`LivePreviewCoalescer`] coalesces rapid cursor movement so `engine.select`
//! runs at most once after movement pauses (~90 ms) and never fires a stale
//! selection after explicit activation or cancellation.

use std::time::Duration;

/// Default settle delay before Explorer live preview switches the active pane.
pub const LIVE_PREVIEW_DEBOUNCE_MS: u64 = 90;
/// Default debounce duration for Explorer live preview.
pub const LIVE_PREVIEW_DEBOUNCE: Duration = Duration::from_millis(LIVE_PREVIEW_DEBOUNCE_MS);

/// Amortized-O(1) cursor tracker over a random-access Explorer list model.
///
/// Always validates its cached index against the caller's `matches_at` probe
/// so external reorders, filters, or insertions never return a stale index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExplorerCursor {
    index: Option<usize>,
}

impl ExplorerCursor {
    pub const fn new() -> Self {
        Self { index: None }
    }

    /// Last known cursor index hint, if any.
    pub const fn index(&self) -> Option<usize> {
        self.index
    }

    /// Records a known index hint (e.g. after a direct cursor assignment).
    pub fn set_hint(&mut self, index: Option<usize>) {
        self.index = index;
    }

    /// Clears the cached index hint (e.g. after a list rebuild).
    pub fn invalidate(&mut self) {
        self.index = None;
    }

    /// Resolves `current`'s index in a list of length `len` without allocating.
    ///
    /// Fast path checks the cached index first, then immediate neighbors,
    /// falling back to a single linear scan only on a cache miss.
    pub fn resolve_index<F>(&mut self, len: usize, current: &str, mut matches_at: F) -> Option<usize>
    where
        F: FnMut(usize, &str) -> bool,
    {
        if len == 0 || current.is_empty() {
            self.index = None;
            return None;
        }
        if let Some(hint) = self.index {
            if hint < len && matches_at(hint, current) {
                return Some(hint);
            }
            if hint + 1 < len && matches_at(hint + 1, current) {
                self.index = Some(hint + 1);
                return Some(hint + 1);
            }
            if let Some(prev) = hint.checked_sub(1)
                && prev < len
                && matches_at(prev, current)
            {
                self.index = Some(prev);
                return Some(prev);
            }
        }
        for i in 0..len {
            if matches_at(i, current) {
                self.index = Some(i);
                return Some(i);
            }
        }
        self.index = None;
        None
    }

    /// Steps the cursor by `delta` (clamped to `0..len`), updating the cached
    /// index. If `current` is absent or empty, lands on row `0`.
    pub fn step<F>(&mut self, len: usize, current: &str, delta: isize, matches_at: F) -> Option<usize>
    where
        F: FnMut(usize, &str) -> bool,
    {
        if len == 0 {
            self.index = None;
            return None;
        }
        let next = match self.resolve_index(len, current, matches_at) {
            None => 0,
            Some(at) => (at as isize).saturating_add(delta).clamp(0, (len - 1) as isize) as usize,
        };
        self.index = Some(next);
        Some(next)
    }

    /// Steps by `delta` with wrap-around modulo `len` (used by global
    /// next/previous chat switching). Falls back to the last row when
    /// `current` is not found.
    pub fn step_wrapping<F>(
        &mut self,
        len: usize,
        current: &str,
        delta: isize,
        matches_at: F,
    ) -> Option<usize>
    where
        F: FnMut(usize, &str) -> bool,
    {
        if len == 0 {
            self.index = None;
            return None;
        }
        let at = self
            .resolve_index(len, current, matches_at)
            .unwrap_or(len - 1);
        let next = (at as isize + delta).rem_euclid(len as isize) as usize;
        self.index = Some(next);
        Some(next)
    }

    /// Jumps to the first row (`0`), returning `None` for an empty list.
    pub fn jump_top(&mut self, len: usize) -> Option<usize> {
        if len == 0 {
            self.index = None;
            None
        } else {
            self.index = Some(0);
            Some(0)
        }
    }

    /// Jumps to the last row (`len - 1`), returning `None` for an empty list.
    pub fn jump_bottom(&mut self, len: usize) -> Option<usize> {
        if len == 0 {
            self.index = None;
            None
        } else {
            let last = len - 1;
            self.index = Some(last);
            Some(last)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingPreview {
    session: String,
    scheduled_at: Duration,
}

/// Pure, deterministic debouncer/coalescer for Explorer `explorer/livePreview`.
///
/// Rapid cursor movement replaces the pending target and resets the deadline.
/// Explicit activation (`Enter`, click, `vim-open`), leaving the Explorer, or
/// disabling preview cancels the pending target and increments `generation` so
/// any late timer firing is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePreviewCoalescer {
    debounce: Duration,
    pending: Option<PendingPreview>,
    generation: u64,
}

impl Default for LivePreviewCoalescer {
    fn default() -> Self {
        Self::new(LIVE_PREVIEW_DEBOUNCE)
    }
}

impl LivePreviewCoalescer {
    pub const fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            pending: None,
            generation: 0,
        }
    }

    pub const fn debounce(&self) -> Duration {
        self.debounce
    }

    /// Monotonic token incremented on every schedule and cancellation.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Currently queued preview session, if any.
    pub fn pending_session(&self) -> Option<&str> {
        self.pending.as_ref().map(|p| p.session.as_str())
    }

    /// Records a cursor movement onto `session` at monotonic timestamp `now`.
    ///
    /// Returns `true` when the caller should arm/restart its single-shot timer
    /// for [`Self::debounce`], or `false` when no preview should run (in which
    /// case any previously queued preview has been cancelled and the caller
    /// should stop its timer).
    pub fn schedule(
        &mut self,
        session: &str,
        now: Duration,
        enabled: bool,
        currently_selected: &str,
    ) -> bool {
        if !enabled
            || session.is_empty()
            || session.starts_with("pair:")
            || session == currently_selected
        {
            self.cancel();
            return false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some(PendingPreview {
            session: session.to_owned(),
            scheduled_at: now,
        });
        true
    }

    /// Cancels any pending preview immediately. Returns `true` if one was armed.
    pub fn cancel(&mut self) -> bool {
        if self.pending.take().is_some() {
            self.generation = self.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Remaining wait time until the pending preview is due at `now`, if any.
    pub fn remaining(&self, now: Duration) -> Option<Duration> {
        let pending = self.pending.as_ref()?;
        let elapsed = now.saturating_sub(pending.scheduled_at);
        Some(self.debounce.saturating_sub(elapsed))
    }

    /// Returns and consumes the pending session once `debounce` has elapsed.
    pub fn poll_due(&mut self, now: Duration) -> Option<String> {
        let due = self
            .pending
            .as_ref()
            .is_some_and(|p| now.saturating_sub(p.scheduled_at) >= self.debounce);
        if due {
            self.pending.take().map(|p| p.session)
        } else {
            None
        }
    }

    /// Consumes the pending session only if `generation` matches the current
    /// generation token (guards timer callbacks against races).
    pub fn take_if_generation(&mut self, generation: u64) -> Option<String> {
        if self.generation != generation {
            return None;
        }
        self.pending.take().map(|p| p.session)
    }
}
