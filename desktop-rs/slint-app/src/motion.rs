//! The shared animation clock (`Motion` in theme.slint): every spinner,
//! shimmer, busy dot and breathing ring reads it instead of
//! `animation-tick()`. A binding on `animation-tick()` keeps Slint drawing
//! at the display's rate for as long as it lives, and each of those frames
//! walks the whole window (180 explorer rows and two chats on a busy fleet):
//! on the software renderer that saturated the UI thread.
//!
//! The clock has two hands, moved on alternate ticks so that no frame
//! repaints both: `spin` (the explorer's spinners and shimmering names,
//! eight times a second) and `glow` (what animates in a chat: the
//! running row's shimmer, the typing dots; twelve times a second). The renderer
//! repaints at most three rectangles, merging the rest: an explorer row and
//! a chat row moving in the same frame became one box over everything
//! between them. Neither hand moves while the window is hidden, motion is
//! reduced, or a chat is actively scrolling (`held`): every scroll frame
//! repaints the chat, and a spinner moving in the same frame merged with it
//! into a box over most of the window.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model};

/// The software-renderer base tick when both hands are active (20 wakeups/s);
/// `hand` emits `glow` at 10 Hz and `spin` at 5 Hz on disjoint ticks (15 fps
/// total) so headless software checks stay <= 20 fps and well inside CPU budget.
pub const TICK: Duration = Duration::from_millis(50);

/// GPU-accelerated (Skia) frame interval when focused (60 Hz; advances all
/// active hands together in a single vsynced GPU composite).
pub const GPU_TICK: Duration = Duration::from_millis(16);

/// GPU-accelerated frame interval while the desktop window is unfocused but
/// still visible (e.g. tiling WM / second monitor: smooth 30 Hz instead of 1 Hz;
/// still drops to `Cadence::Occluded` = 0 Hz if the compositor stops redrawing).
const GPU_UNFOCUSED_TICK: Duration = Duration::from_millis(33);

/// Slow guard poll used only while an animation is active in state, but the
/// window is hidden or reduced-motion is enabled (so external toggles like
/// `ChatLook.set_window_shown(true)` resume promptly without high-rate wakeups).
const PAUSED_CHECK: Duration = Duration::from_millis(250);

/// Software-renderer interval when only `spin` is active (~12.5 Hz).
const SPIN_ONLY_TICK: Duration = Duration::from_millis(80);

/// Software-renderer interval when only `glow` is active (~15 Hz, <= 20 fps live check cap).
const GLOW_ONLY_TICK: Duration = Duration::from_millis(66);

/// Watchdog interval while a chat scrolls (`held`): neither hand advances
/// during scrolling, and this guard clears an orphaned hold after `HOLD_AT_MOST`.
const HELD_TICK: Duration = Duration::from_millis(250);

/// Software-renderer interval while a desktop window is unfocused: alternates
/// hands every 125 ms (4 Hz per hand) instead of 1 Hz.
const UNFOCUSED_TICK: Duration = Duration::from_millis(125);

/// Consecutive desktop ticks with zero `WindowEvent::RedrawRequested` before
/// assuming the surface is compositor-occluded (e.g. inactive Wayland
/// workspace) or all active spinners are scrolled off-screen, stopping the
/// timer completely until the next redraw or focus gain.
const OCCLUDE_AFTER: u8 = 4;

/// Which hand moves on software-renderer tick `n` (200 ms cycle of 4 × 50 ms):
/// `glow` twice (10 Hz), `spin` once (5 Hz), never both on the same tick (15 fps total).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hand {
    Spin,
    Glow,
}

pub fn hand(n: u64) -> Option<Hand> {
    match n % 4 {
        1 | 3 => Some(Hand::Glow),
        2 => Some(Hand::Spin),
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

    #[cfg(test)]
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
    GpuUnfocused,
    Held,
    SpinOnly,
    GlowOnly,
    Both,
    GpuSmooth,
}

impl Cadence {
    fn interval(self) -> Option<Duration> {
        match self {
            Cadence::Stopped | Cadence::Occluded => None,
            Cadence::Paused => Some(PAUSED_CHECK),
            Cadence::Unfocused => Some(UNFOCUSED_TICK),
            Cadence::GpuUnfocused => Some(GPU_UNFOCUSED_TICK),
            Cadence::Held => Some(HELD_TICK),
            Cadence::SpinOnly => Some(SPIN_ONLY_TICK),
            Cadence::GlowOnly => Some(GLOW_ONLY_TICK),
            Cadence::Both => Some(TICK),
            Cadence::GpuSmooth => Some(GPU_TICK),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn target_cadence(
    demand: Demand,
    window_shown: bool,
    reduced_motion: bool,
    headless: bool,
    gpu: bool,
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
        if gpu { Cadence::GpuUnfocused } else { Cadence::Unfocused }
    } else if held {
        Cadence::Held
    } else if gpu {
        Cadence::GpuSmooth
    } else if demand.spin && demand.glow {
        Cadence::Both
    } else if demand.glow {
        Cadence::GlowOnly
    } else {
        Cadence::SpinOnly
    }
}

fn detect_gpu(headless: bool) -> bool {
    if headless {
        return false;
    }
    if let Ok(backend) = std::env::var("SLINT_BACKEND")
        && backend.to_ascii_lowercase().contains("software")
    {
        return false;
    }
    true
}

thread_local! {
    static TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static CADENCE: Cell<Cadence> = const { Cell::new(Cadence::Stopped) };
    static HEADLESS: Cell<bool> = const { Cell::new(false) };
    static GPU: Cell<bool> = const { Cell::new(false) };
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
    GPU.with(|g| g.set(detect_gpu(headless)));
    sync_now();
}

/// Called from `WindowEvent::RedrawRequested` on the real desktop window:
/// confirms the compositor is drawing frames and wakes an occluded clock.
pub fn note_redraw() {
    UNCONFIRMED_TICKS.with(|u| u.set(0));
    if CADENCE.with(Cell::get) == Cadence::Occluded && !WAKE_QUEUED.with(|w| w.replace(true)) {
        let _ = slint::invoke_from_event_loop(|| {
            crate::note_window_active();
            sync_now();
        });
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

/// Called from Slint when a transcript starts or finishes scrolling (`Motion.held`).
pub fn on_held_changed(held: bool) {
    HELD.with(|h| h.set(if held { Some(Instant::now()) } else { None }));
    sync_now();
}

/// Refreshes the hold deadline while the reader keeps scrolling so continuous
/// scrolls longer than `HOLD_AT_MOST` never wake background spinners mid-scroll.
pub fn note_scroll() {
    HELD.with(|h| h.set(Some(Instant::now())));
    if let Some(window) = crate::window() {
        let motion = window.global::<crate::Motion>();
        if !motion.get_held() {
            motion.set_held(true);
        }
    }
    if CADENCE.with(Cell::get) != Cadence::Held && DEMAND.with(Cell::get).any() {
        sync_now();
    }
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
    let mut glow = false;
    let mut spin = (surface == "updates"
        && (window.global::<crate::UpdatesBridge>().get_loading()
            || window.global::<crate::UpdatesBridge>().get_jobs().iter().any(|j| j.active)))
        || (surface == "artifacts" && window.global::<crate::ArtifactsLibraryBridge>().get_loading())
        || (surface == "teams" && window.global::<crate::TeamsBridge>().get_loading())
        || (surface == "intentions"
            && (window.global::<crate::IntentionsBridge>().get_loading()
                || window.global::<crate::IntentionsBridge>().get_mutating()))
        || (surface == "dashboards"
            && (window.global::<crate::DashboardsBridge>().get_loading()
                || window.global::<crate::DashboardsBridge>().get_detail_loading()
                || window.global::<crate::DashboardsBridge>().get_action_running()))
        || overlay_has_spinner(&overlay)
        || {
            let pb = window.global::<crate::PlaybackBridge>();
            pb.get_preparing()
                || (pb.get_kind() == "video"
                    && (pb.get_voice_recording()
                        || pb.get_voice_transcribing() > 0
                        || pb.get_work_active()))
        };
    for view in app.panes.iter() {
        if !view.shown {
            continue;
        }
        if view.working {
            glow = true;
        }
        if view.chip_acting {
            spin = true;
        }
    }
    if !glow && surface == "chats" {
        let panes = app.pane_state.borrow();
        glow = panes.iter().any(|pane| pane.is_shown() && pane.has_shimmer);
    }
    if !spin && window.get_sidebar_visible() {
        spin = app.has_running_process_chat.get();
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
        GPU.with(Cell::get),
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
    if target == Cadence::Occluded {
        crate::trim_memory_if_needed();
    }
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
            HELD.with(|h| h.set(None));
        }
    } else {
        HELD.with(|h| h.set(None));
    }
    let headless = HEADLESS.with(Cell::get);
    let gpu = GPU.with(Cell::get);
    let target = target_cadence(
        demand,
        look.get_window_shown(),
        look.get_reduced_motion(),
        headless,
        gpu,
        crate::platform::desktop::is_focused(),
        motion.get_held(),
        UNCONFIRMED_TICKS.with(Cell::get),
    );
    if target != CADENCE.with(Cell::get) {
        set_cadence(target);
    }
    let (advance_spin, advance_glow) = match target {
        Cadence::Stopped | Cadence::Occluded | Cadence::Paused | Cadence::Held => return,
        Cadence::GpuSmooth | Cadence::GpuUnfocused => (demand.spin, demand.glow),
        Cadence::SpinOnly => (demand.spin, false),
        Cadence::GlowOnly => (false, demand.glow),
        Cadence::Unfocused => {
            let spin_turn = ALT_HAND.with(|a| {
                let v = a.get();
                a.set(!v);
                v
            });
            let h = if spin_turn { Hand::Spin } else { Hand::Glow };
            (h == Hand::Spin && demand.spin, h == Hand::Glow && demand.glow)
        }
        Cadence::Both => {
            let n = TICKS.with(|t| {
                t.set(t.get() + 1);
                t.get()
            });
            match hand(n) {
                Some(Hand::Spin) => (demand.spin, false),
                Some(Hand::Glow) => (false, demand.glow),
                None => (false, false),
            }
        }
    };
    if !advance_spin && !advance_glow {
        return;
    }
    if !headless {
        UNCONFIRMED_TICKS.with(|u| u.set(u.get().saturating_add(1)));
    }
    let now = ORIGIN.with(Instant::elapsed).as_millis() as i64;
    if advance_spin {
        motion.set_spin(now);
    }
    if advance_glow {
        motion.set_glow(now);
    }
}

#[cfg(test)]
mod tests {
    use super::{Cadence, Demand, Hand, OCCLUDE_AFTER, TICK, hand, target_cadence};

    #[test]
    fn software_hand_splits_spin_and_glow_without_overlap() {
        // Six seconds of ticks at 20 Hz: 5 spin/s, 10 glow/s, 15 total/s, never both on one tick.
        let ticks = 6000 / TICK.as_millis() as u64;
        let hands: Vec<Option<Hand>> = (1..=ticks).map(hand).collect();
        let spins = hands.iter().filter(|h| **h == Some(Hand::Spin)).count();
        let glows = hands.iter().filter(|h| **h == Some(Hand::Glow)).count();
        assert_eq!(spins, 30, "{spins} spins in 6 s");
        assert_eq!(glows, 60, "{glows} glows in 6 s");
        assert_eq!(
            hands[..8],
            [
                Some(Hand::Glow),
                Some(Hand::Spin),
                Some(Hand::Glow),
                None,
                Some(Hand::Glow),
                Some(Hand::Spin),
                Some(Hand::Glow),
                None,
            ]
        );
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
    fn cadence_matches_demand_focus_scroll_occlusion_and_gpu() {
        let idle = Demand::default();
        let spin = Demand { spin: true, glow: false };
        let glow = Demand { spin: false, glow: true };
        let both = Demand { spin: true, glow: true };
        assert_eq!(target_cadence(idle, true, false, false, false, true, false, 0), Cadence::Stopped);
        assert_eq!(target_cadence(both, false, false, false, true, true, false, 0), Cadence::Paused);
        assert_eq!(target_cadence(both, true, true, false, true, true, false, 0), Cadence::Paused);
        assert_eq!(target_cadence(spin, true, false, false, true, true, false, OCCLUDE_AFTER), Cadence::Occluded);
        assert_eq!(target_cadence(spin, true, false, false, false, false, false, 0), Cadence::Unfocused);
        assert_eq!(target_cadence(spin, true, false, false, true, false, false, 0), Cadence::GpuUnfocused);
        assert_eq!(target_cadence(both, true, false, false, true, true, true, 0), Cadence::Held);
        assert_eq!(target_cadence(spin, true, false, false, false, true, false, 0), Cadence::SpinOnly);
        assert_eq!(target_cadence(glow, true, false, false, false, true, false, 0), Cadence::GlowOnly);
        assert_eq!(target_cadence(both, true, false, false, false, true, false, 0), Cadence::Both);
        assert_eq!(target_cadence(both, true, false, false, true, true, false, 0), Cadence::GpuSmooth);
        assert_eq!(target_cadence(spin, true, false, false, true, true, false, 0), Cadence::GpuSmooth);
        // Headless checks ignore desktop focus, occlusion backpressure, and GPU mode.
        assert_eq!(target_cadence(spin, true, false, true, false, false, false, OCCLUDE_AFTER), Cadence::SpinOnly);
        assert_eq!(target_cadence(both, true, false, true, false, false, false, OCCLUDE_AFTER), Cadence::Both);
    }
}
