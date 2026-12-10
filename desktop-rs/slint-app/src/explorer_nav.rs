//! Explorer cursor navigation and debounced live-preview timer wiring.
//!
//! Uses [`clarp_presenter::explorer_nav::ExplorerCursor`] for amortized-O(1)
//! cursor stepping directly against the Slint `Model` (zero `Vec<String>`
//! cloning per key-repeat tick) and
//! [`clarp_presenter::explorer_nav::LivePreviewCoalescer`] backed by a single
//! reusable [`slint::Timer`] (~90 ms single-shot) so rapid held-down arrow
//! bursts trigger at most one `engine.select` + `pump_now` after movement
//! pauses.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use clarp_presenter::explorer_nav::{ExplorerCursor, LivePreviewCoalescer};
use slint::{Model, SharedString, Timer, TimerMode};

use crate::{App, AppWindow, pump_now};

struct NavState {
    cursor: ExplorerCursor,
    preview: LivePreviewCoalescer,
    epoch: Instant,
    timer: Timer,
}

impl NavState {
    fn new() -> Self {
        Self {
            cursor: ExplorerCursor::new(),
            preview: LivePreviewCoalescer::default(),
            epoch: Instant::now(),
            timer: Timer::default(),
        }
    }
}

thread_local! {
    static NAV: RefCell<NavState> = RefCell::new(NavState::new());
}

fn schedule_preview(state: &mut NavState, app: &App, session: &str) {
    let (enabled, selected) = {
        let engine = app.engine.borrow();
        (
            engine.settings().boolean("explorer/livePreview", false),
            engine.selected_session().to_owned(),
        )
    };
    let now = state.epoch.elapsed();
    if state.preview.schedule(session, now, enabled, &selected) {
        let generation = state.preview.generation();
        let delay = state.preview.debounce();
        state.timer.start(TimerMode::SingleShot, delay, move || {
            fire_preview(generation);
        });
    } else {
        state.timer.stop();
    }
}

fn fire_preview(generation: u64) {
    let target = NAV.with(|nav| nav.borrow_mut().preview.take_if_generation(generation));
    let Some(target) = target else {
        return;
    };
    let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
        return;
    };
    let should_preview = {
        let engine = app.engine.borrow();
        engine.settings().boolean("explorer/livePreview", false)
            && window.get_sidebar_focused()
            && window.get_sidebar_cursor() == target.as_str()
            && !target.starts_with("pair:")
            && engine.selected_session() != target.as_str()
    };
    if !should_preview {
        return;
    }
    app.previewing.set(true);
    app.engine.borrow_mut().select(&target);
    pump_now(&app);
    app.previewing.set(false);
    window.set_sidebar_cursor(target.as_str().into());
}

/// Cancels any pending live-preview timer immediately (called on Enter, click,
/// `vim-open`, turning preview off, or leaving the Explorer).
pub fn cancel_preview() {
    NAV.with(|nav| {
        let mut state = nav.borrow_mut();
        state.preview.cancel();
        state.timer.stop();
    });
}

/// Clears the cached cursor index hint after the chats model is rebuilt.
pub fn invalidate_cursor() {
    NAV.with(|nav| nav.borrow_mut().cursor.invalidate());
}

/// Steps the Explorer cursor by `delta` rows directly over the Slint model
/// (zero `Vec<String>` allocations) and arms the debounced live preview when
/// enabled.
pub fn step(app: &Rc<App>, window: &AppWindow, delta: isize) -> bool {
    let chats = window.get_chats();
    let len = chats.row_count();
    if len == 0 {
        NAV.with(|nav| nav.borrow_mut().cursor.invalidate());
        return false;
    }
    let current = window.get_sidebar_cursor();
    let next: Option<SharedString> = NAV.with(|nav| {
        let mut state = nav.borrow_mut();
        let next_idx = state.cursor.step(len, current.as_str(), delta, |i, session| {
            chats.row_data(i).is_some_and(|row| row.session == session)
        })?;
        let next_session = chats.row_data(next_idx)?.session;
        if next_session != current {
            window.set_sidebar_cursor(next_session.clone());
            schedule_preview(&mut state, app, next_session.as_str());
        }
        Some(next_session)
    });
    next.is_some()
}

/// Jumps the Explorer cursor directly to the first (`top = true`) or last row
/// without allocating a session list, arming debounced live preview if enabled.
pub fn jump_edge(app: &Rc<App>, window: &AppWindow, top: bool) -> bool {
    let chats = window.get_chats();
    let len = chats.row_count();
    if len == 0 {
        NAV.with(|nav| nav.borrow_mut().cursor.invalidate());
        return false;
    }
    let current = window.get_sidebar_cursor();
    NAV.with(|nav| {
        let mut state = nav.borrow_mut();
        let idx = if top {
            state.cursor.jump_top(len)
        } else {
            state.cursor.jump_bottom(len)
        };
        let Some(idx) = idx else { return false };
        let Some(next_session) = chats.row_data(idx).map(|row| row.session) else {
            return false;
        };
        if next_session != current {
            window.set_sidebar_cursor(next_session.clone());
            schedule_preview(&mut state, app, next_session.as_str());
        }
        true
    })
}

/// Resolves the next/previous chat with wrap-around for global switching
/// (`next-agent` / `previous-agent`) without allocating a session `Vec`.
pub fn step_wrapping(window: &AppWindow, current: &str, delta: isize) -> Option<String> {
    let chats = window.get_chats();
    let len = chats.row_count();
    if len == 0 {
        return None;
    }
    let mut probe = ExplorerCursor::new();
    let idx = probe.step_wrapping(len, current, delta, |i, session| {
        chats.row_data(i).is_some_and(|row| row.session == session)
    })?;
    chats.row_data(idx).map(|row| row.session.to_string())
}

/// Looks up `session`'s row index in the shown sidebar list, using the cached
/// O(1) cursor hint for the main chats list before scanning.
pub fn row_index(window: &AppWindow, session: &str, kind: &str) -> i32 {
    if kind == "chats" || kind.is_empty() {
        let chats = window.get_chats();
        let len = chats.row_count();
        return NAV
            .with(|nav| {
                nav.borrow_mut().cursor.resolve_index(len, session, |i, s| {
                    chats.row_data(i).is_some_and(|row| row.session == s)
                })
            })
            .map_or(-1, |at| at as i32);
    }
    let rows = match kind {
        "rooms" => window.get_rooms(),
        "archived" => window.get_archived(),
        _ => window.get_chats(),
    };
    let len = rows.row_count();
    for i in 0..len {
        if rows.row_data(i).is_some_and(|row| row.session == session) {
            return i as i32;
        }
    }
    -1
}
