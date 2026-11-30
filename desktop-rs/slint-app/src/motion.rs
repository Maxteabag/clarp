//! The shared animation clock (`Motion` in theme.slint): every spinner,
//! shimmer, busy dot and breathing ring reads it instead of
//! `animation-tick()`. A binding on `animation-tick()` keeps Slint drawing
//! at the display's rate for as long as it lives, and each of those frames
//! walks the whole window (180 explorer rows and two chats on a busy fleet):
//! on the software renderer that saturated the UI thread.
//!
//! The clock has two hands, moved on alternate ticks so that no frame
//! repaints both: `spin` (the explorer's spinners and shimmering names,
//! about ten times a second) and `glow` (what animates in a chat: the
//! running row's shimmer, the typing dots; about twenty). The renderer
//! repaints at most three rectangles, merging the rest: an explorer row and
//! a chat row moving in the same frame became one box over everything
//! between them. Neither hand moves while the window is hidden or motion is
//! reduced. While a chat scrolls (`held`) each moves twice a second: every
//! scroll frame repaints the chat, and a spinner moving in the same frame
//! merged with it into a box over most of the window.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model};

/// The clock's tick, about a 60 Hz frame; each hand moves on its own ticks
/// (`hand`). A 25 ms tick fell between the chat's 16 ms timers and moved
/// where a send's flight was sampled against its bubble.
pub const TICK: Duration = Duration::from_millis(17);

/// Slow guard poll used only while an animation is active in state, but the
/// window is hidden or reduced-motion is enabled (so external toggles like
/// `ChatLook.set_window_shown(true)` resume promptly without 60 Hz wakeups).
const PAUSED_CHECK: Duration = Duration::from_millis(250);

/// Interval when only `spin` is active (~10 Hz, matching `hand`).
const SPIN_ONLY_TICK: Duration = Duration::from_millis(102);

/// Interval when only `glow` is active (~20 Hz, matching `hand`).
const GLOW_ONLY_TICK: Duration = Duration::from_millis(51);

/// Interval while a chat scrolls (`held`): alternates hands every 255 ms so
/// each moves twice a second apart, without waking at 60 Hz.
const HELD_TICK: Duration = Duration::from_millis(255);

/// Interval while a real desktop window is unfocused: alternates hands every
/// 500 ms (1 Hz per hand) instead of spinning at 60 Hz in the background.
const UNFOCUSED_TICK: Duration = Duration::from_millis(500);

/// Consecutive desktop ticks with zero `WindowEvent::RedrawRequested` before
/// assuming the surface is compositor-occluded (e.g. inactive Wayland
/// workspace) or all active spinners are scrolled off-screen, stopping the
/// timer completely until the next redraw or focus gain.
const OCCLUDE_AFTER: u8 = 2;

/// Which hand moves on tick `n`: `glow` on every third (51 ms, ~20 a
/// second), `spin` on every sixth, offset (102 ms, ~10), never both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hand {
    Spin,
    Glow,
}

pub fn hand(n: u64) -> Option<Hand> {
    if n % 3 == 1 {
        Some(Hand::Glow)
    } else if n % 6 == 3 {
        Some(Hand::Spin)
    } else {
        None
    }
}

/// Which hand moves on tick `n` while a chat scrolls: each every thirtieth
/// (510 ms), apart.
#[cfg(test)]
pub fn held_hand(n: u64) -> Option<Hand> {
    match n % 30 {
        1 => Some(Hand::Glow),
        16 => Some(Hand::Spin),
        _ => None,
    }
}

/// Which animation hands have at least one active consumer right now.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Demand {
    pub spin: bool,
    pub glow: bool,
}

impl Demand {
    pub fn any(self) -> bool {
        self.spin || self.glow
    }

    pub fn wants(self, hand: Hand) -> bool {
        match hand {
            Hand::Spin => self.spin,
            Hand::Glow => self.glow,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cadence {
    Stopped,
    Occluded,
    Paused,
    Unfocused,
    Held,
    SpinOnly,
    GlowOnly,
    Both,
}

impl Cadence {
    fn interval(self) -> Option<Duration> {
        match self {
            Cadence::Stopped | Cadence::Occluded => None,
            Cadence::Paused => Some(PAUSED_CHECK),
            Cadence::Unfocused => Some(UNFOCUSED_TICK),
            Cadence::Held => Some(HELD_TICK),
            Cadence::SpinOnly => Some(SPIN_ONLY_TICK),
            Cadence::GlowOnly => Some(GLOW_ONLY_TICK),
            Cadence::Both => Some(TICK),
        }
    }
}

fn target_cadence(
    demand: Demand,
    window_shown: bool,
    reduced_motion: bool,
    headless: bool,
    focused: bool,
    held: bool,
    unconfirmed: u8,
) -> Cadence {
    if !demand.any() {
        Cadence::Stopped
    } else if !window_shown || reduced_motion {
        Cadence::Paused
    } else if !headless && unconfirmed >= OCCLUDE_AFTER {
        Cadence::Occluded
    } else if !headless && !focused {
        Cadence::Unfocused
    } else if held {
        Cadence::Held
    } else if demand.spin && demand.glow {
        Cadence::Both
    } else if demand.glow {
        Cadence::GlowOnly
    } else {
        Cadence::SpinOnly
    }
}

thread_local! {
    static TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static CADENCE: Cell<Cadence> = const { Cell::new(Cadence::Stopped) };
    static HEADLESS: Cell<bool> = const { Cell::new(false) };
    static DEMAND: Cell<Demand> = const { Cell::new(Demand { spin: false, glow: false }) };
    static ORIGIN: Instant = Instant::now();
    static TICKS: Cell<u64> = const { Cell::new(0) };
    static ALT_HAND: Cell<bool> = const { Cell::new(false) };
    static UNCONFIRMED_TICKS: Cell<u8> = const { Cell::new(0) };
    static WAKE_QUEUED: Cell<bool> = const { Cell::new(false) };
    /// Since when the clock has been held.
    static HELD: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// A hold lasts this long at most: a pane closed while it scrolled leaves
/// no one to let go.
const HOLD_AT_MOST: Duration = Duration::from_secs(3);

/// Initializes the clock mode (real desktop vs headless checks). The timer
/// starts on demand once [`sync`] sees an active spinner or glow consumer.
pub fn start(headless: bool) {
    HEADLESS.with(|h| h.set(headless));
    sync_now();
}

/// Called from `WindowEvent::RedrawRequested` on the real desktop window:
/// confirms the compositor is drawing frames and wakes an occluded clock.
pub fn note_redraw() {
    UNCONFIRMED_TICKS.with(|u| u.set(0));
    if CADENCE.with(Cell::get) == Cadence::Occluded && !WAKE_QUEUED.with(|w| w.replace(true)) {
        let _ = slint::invoke_from_event_loop(sync_now);
    }
}

/// Called when desktop window focus changes: resets occlusion tracking on
/// focus gain and adjusts timer cadence immediately.
pub fn on_focus_changed(focused: bool) {
    if focused {
        UNCONFIRMED_TICKS.with(|u| u.set(0));
    }
    sync_now();
}

/// Overlays that can display an animated spinner (`Busy` or `ProcessSpinner`).
fn overlay_has_spinner(overlay: &str) -> bool {
    matches!(
        overlay,
        "processes"
            | "profile"
            | "publications"
            | "voices"
            | "orchestrator"
            | "launch"
            | "assign"
            | "queue"
            | "connection"
            | "preview-versions"
    )
}

/// Recomputes animation demand from the live app & window state and starts,
/// slows, or stops the timer accordingly. When nothing is animating, the
/// timer is stopped completely (0 wakeups/sec).
pub fn sync(app: &crate::App, window: &crate::AppWindow) {
    WAKE_QUEUED.with(|w| w.set(false));
    let surface = window.get_surface();
    let overlay = app.overlay.borrow().clone();
    let mut glow = overlay == "overview" && app.chats.iter().any(|c| c.busy);
    let mut spin = (surface == "updates"
        && (window.get_updates_loading()
            || window.get_update_jobs().iter().any(|j| j.active)))
        || (surface == "teams" && window.get_teams_loading())
        || overlay_has_spinner(&overlay)
        || window.global::<crate::PlaybackBridge>().get_preparing();
    for view in app.panes.iter() {
        if view.working {
            glow = true;
        }
        if view.chip_acting {
            spin = true;
        }
    }
    if !glow && surface == "chats" {
        let panes = app.pane_state.borrow();
        glow = panes.iter().any(|pane| {
            (0..pane.messages.row_count()).any(|i| {
                pane.messages
                    .row_data(i)
                    .is_some_and(|row| !row.live.shimmer.is_empty())
            })
        });
    }
    if !spin && window.get_sidebar_visible() {
        spin = app
            .chats
            .iter()
            .any(|chat| chat.busy || chat.running_processes > 0);
    }
    let demand = Demand { spin, glow };
    let prev = DEMAND.with(|d| d.replace(demand));
    if demand != prev && demand.any() {
        UNCONFIRMED_TICKS.with(|u| u.set(0));
    }
    let look = window.global::<crate::ChatLook>();
    let motion = window.global::<crate::Motion>();
    let target = target_cadence(
        demand,
        look.get_window_shown(),
        look.get_reduced_motion(),
        HEADLESS.with(Cell::get),
        crate::platform::desktop::is_focused(),
        motion.get_held(),
        UNCONFIRMED_TICKS.with(Cell::get),
    );
    set_cadence(target);
}

/// Convenience wrapper for callbacks without `(app, window)` in hand.
pub fn sync_now() {
    if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
        sync(&app, &window);
    }
}

fn set_cadence(target: Cadence) {
    let current = CADENCE.with(Cell::get);
    if current == target {
        return;
    }
    CADENCE.with(|c| c.set(target));
    TIMER.with(|slot| match target.interval() {
        None => {
            slot.borrow_mut().take();
        }
        Some(interval) => {
            let timer = slint::Timer::default();
            timer.start(slint::TimerMode::Repeated, interval, tick);
            *slot.borrow_mut() = Some(timer);
        }
    });
}

fn tick() {
    let demand = DEMAND.with(Cell::get);
    if !demand.any() {
        set_cadence(Cadence::Stopped);
        return;
    }
    let Some(window) = crate::window() else { return };
    let look = window.global::<crate::ChatLook>();
    let motion = window.global::<crate::Motion>();
    if motion.get_held() {
        let since = HELD.with(|h| {
            let since = h.get().unwrap_or_else(Instant::now);
            h.set(Some(since));
            since
        });
        if since.elapsed() > HOLD_AT_MOST {
            motion.set_held(false);
        }
    } else {
        HELD.with(|h| h.set(None));
    }
    let headless = HEADLESS.with(Cell::get);
    let target = target_cadence(
        demand,
        look.get_window_shown(),
        look.get_reduced_motion(),
        headless,
        crate::platform::desktop::is_focused(),
        motion.get_held(),
        UNCONFIRMED_TICKS.with(Cell::get),
    );
    if target != CADENCE.with(Cell::get) {
        set_cadence(target);
    }
    let next_hand = match target {
        Cadence::Stopped | Cadence::Occluded | Cadence::Paused => return,
        Cadence::SpinOnly => Some(Hand::Spin),
        Cadence::GlowOnly => Some(Hand::Glow),
        Cadence::Held | Cadence::Unfocused => {
            let spin_turn = ALT_HAND.with(|a| {
                let v = a.get();
                a.set(!v);
                v
            });
            Some(if spin_turn { Hand::Spin } else { Hand::Glow })
        }
        Cadence::Both => {
            let n = TICKS.with(|t| {
                t.set(t.get() + 1);
                t.get()
            });
            hand(n)
        }
    };
    let Some(hand) = next_hand else {
        return;
    };
    if !demand.wants(hand) {
        return;
    }
    if !headless {
        UNCONFIRMED_TICKS.with(|u| u.set(u.get().saturating_add(1)));
    }
    let now = ORIGIN.with(Instant::elapsed).as_millis() as i64;
    match hand {
        Hand::Spin => motion.set_spin(now),
        Hand::Glow => motion.set_glow(now),
    }
}

#[cfg(test)]
mod tests {
    use super::{Cadence, Demand, Hand, OCCLUDE_AFTER, TICK, hand, held_hand, target_cadence};

    #[test]
    fn while_a_chat_scrolls_each_hand_moves_twice_a_second_apart() {
        let ticks = 6000 / TICK.as_millis() as u64;
        let hands: Vec<Option<Hand>> = (1..=ticks).map(held_hand).collect();
        let spins = hands.iter().filter(|h| **h == Some(Hand::Spin)).count();
        let glows = hands.iter().filter(|h| **h == Some(Hand::Glow)).count();
        assert!((11..=12).contains(&spins), "{spins} spins in 6 s");
        assert!((11..=12).contains(&glows), "{glows} glows in 6 s");
    }

    #[test]
    fn spin_moves_ten_times_a_second_glow_twenty_and_never_together() {
        // Six seconds of ticks: at most 10 and 20 moves a second.
        let ticks = 6000 / TICK.as_millis() as u64;
        let hands: Vec<Option<Hand>> = (1..=ticks).map(hand).collect();
        let spins = hands.iter().filter(|h| **h == Some(Hand::Spin)).count();
        let glows = hands.iter().filter(|h| **h == Some(Hand::Glow)).count();
        assert!((55..=60).contains(&spins), "{spins} spins in 6 s");
        assert!((110..=120).contains(&glows), "{glows} glows in 6 s");
        assert_eq!(hands[..6], [Some(Hand::Glow), None, Some(Hand::Spin), Some(Hand::Glow), None, None]);
    }

    #[test]
    fn idle_demand_wants_neither_hand_and_split_demand_gates_each_hand() {
        let idle = Demand::default();
        assert!(!idle.any());
        assert!(!idle.wants(Hand::Spin) && !idle.wants(Hand::Glow));
        let spin_only = Demand { spin: true, glow: false };
        assert!(spin_only.any() && spin_only.wants(Hand::Spin) && !spin_only.wants(Hand::Glow));
        let glow_only = Demand { spin: false, glow: true };
        assert!(glow_only.any() && !glow_only.wants(Hand::Spin) && glow_only.wants(Hand::Glow));
    }

    #[test]
    fn cadence_matches_demand_focus_scroll_and_occlusion() {
        let idle = Demand::default();
        let spin = Demand { spin: true, glow: false };
        let glow = Demand { spin: false, glow: true };
        let both = Demand { spin: true, glow: true };
        assert_eq!(target_cadence(idle, true, false, false, true, false, 0), Cadence::Stopped);
        assert_eq!(target_cadence(both, false, false, false, true, false, 0), Cadence::Paused);
        assert_eq!(target_cadence(both, true, true, false, true, false, 0), Cadence::Paused);
        assert_eq!(target_cadence(spin, true, false, false, true, false, OCCLUDE_AFTER), Cadence::Occluded);
        assert_eq!(target_cadence(spin, true, false, false, false, false, 0), Cadence::Unfocused);
        assert_eq!(target_cadence(both, true, false, false, true, true, 0), Cadence::Held);
        assert_eq!(target_cadence(spin, true, false, false, true, false, 0), Cadence::SpinOnly);
        assert_eq!(target_cadence(glow, true, false, false, true, false, 0), Cadence::GlowOnly);
        assert_eq!(target_cadence(both, true, false, false, true, false, 0), Cadence::Both);
        // Headless checks ignore desktop focus and occlusion backpressure.
        assert_eq!(target_cadence(spin, true, false, true, false, false, OCCLUDE_AFTER), Cadence::SpinOnly);
        assert_eq!(target_cadence(both, true, false, true, false, false, OCCLUDE_AFTER), Cadence::Both);
    }
}
