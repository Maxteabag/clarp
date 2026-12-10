//! Deterministic Desktop Explorer navigation and live-preview stress tests.
//!
//! Exercises 200-chat rosters under 30 Hz and 60 Hz held-down key-repeat
//! bursts, verifying:
//! - Live-preview coalescing (<= 2 triggers across 120 rapid steps instead of 120)
//! - Sub-millisecond throughput (< 50 ms total CPU for 1,000 cursor steps) and
//!   O(1) cached cursor probes (no O(N) full-roster scan per repeat tick)
//! - Zero stale selections after Enter/cancel, turning preview off, or late
//!   generation callbacks
//! - Boundary safety at index 0, len - 1, single-item, and empty lists

use std::time::{Duration, Instant};

use clarp_presenter::explorer_nav::{
    ExplorerCursor, LIVE_PREVIEW_DEBOUNCE, LivePreviewCoalescer,
};

fn fleet(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("agent-{i:03}")).collect()
}

#[test]
fn rapid_60hz_held_down_burst_coalesces_live_preview_over_200_chats() {
    let sessions = fleet(200);
    let mut cursor = ExplorerCursor::new();
    let mut coalescer = LivePreviewCoalescer::default();

    let mut current = sessions[0].clone();
    let mut selected = sessions[0].clone();
    let mut preview_fires: Vec<String> = Vec::new();
    let mut now = Duration::ZERO;
    let tick = Duration::from_micros(16_667); // ~60 Hz held-down key repeat

    // 120 rapid Down steps in ~2.0 seconds.
    for _ in 0..120 {
        now += tick;
        let idx = cursor
            .step(sessions.len(), &current, 1, |i, s| sessions[i] == s)
            .expect("non-empty fleet");
        current = sessions[idx].clone();
        coalescer.schedule(&current, now, true, &selected);
        if let Some(target) = coalescer.poll_due(now) {
            selected = target.clone();
            preview_fires.push(target);
        }
    }

    assert_eq!(cursor.index(), Some(120));
    assert_eq!(current, "agent-120");
    assert!(
        preview_fires.is_empty(),
        "no preview should fire mid-burst during 60Hz hold: {preview_fires:?}"
    );

    // User pauses for >= 90ms debounce window: fires exactly once for final row.
    now += LIVE_PREVIEW_DEBOUNCE;
    if let Some(target) = coalescer.poll_due(now) {
        selected = target.clone();
        preview_fires.push(target);
    }

    assert!(
        preview_fires.len() <= 2,
        "expected <= 2 coalesced previews across 120 steps, got {}",
        preview_fires.len()
    );
    assert_eq!(preview_fires, vec!["agent-120"]);
    assert_eq!(selected, "agent-120");

    // Polling again later never double-fires.
    now += Duration::from_millis(500);
    assert_eq!(coalescer.poll_due(now), None);
}

#[test]
fn rapid_30hz_held_down_and_up_bursts_coalesce_cleanly() {
    let sessions = fleet(200);
    let mut cursor = ExplorerCursor::new();
    let mut coalescer = LivePreviewCoalescer::default();

    let mut current = sessions[0].clone();
    let mut selected = sessions[0].clone();
    let mut preview_fires = Vec::new();
    let mut now = Duration::ZERO;
    let tick_30hz = Duration::from_millis(33); // ~30 Hz key repeat

    // Burst 1: 60 steps down in ~2 seconds.
    for _ in 0..60 {
        now += tick_30hz;
        let idx = cursor
            .step(sessions.len(), &current, 1, |i, s| sessions[i] == s)
            .unwrap();
        current = sessions[idx].clone();
        coalescer.schedule(&current, now, true, &selected);
        if let Some(target) = coalescer.poll_due(now) {
            selected = target.clone();
            preview_fires.push(target);
        }
    }
    assert_eq!(preview_fires.len(), 0);
    now += LIVE_PREVIEW_DEBOUNCE;
    if let Some(target) = coalescer.poll_due(now) {
        selected = target.clone();
        preview_fires.push(target);
    }
    assert_eq!(preview_fires, vec!["agent-060"]);

    // Burst 2: 35 steps up at 30 Hz, then settle.
    for _ in 0..35 {
        now += tick_30hz;
        let idx = cursor
            .step(sessions.len(), &current, -1, |i, s| sessions[i] == s)
            .unwrap();
        current = sessions[idx].clone();
        coalescer.schedule(&current, now, true, &selected);
        if let Some(target) = coalescer.poll_due(now) {
            selected = target.clone();
            preview_fires.push(target);
        }
    }
    now += LIVE_PREVIEW_DEBOUNCE;
    if let Some(target) = coalescer.poll_due(now) {
        selected = target.clone();
        preview_fires.push(target);
    }

    assert_eq!(cursor.index(), Some(25));
    assert_eq!(current, "agent-025");
    assert_eq!(selected, "agent-025");
    assert_eq!(preview_fires, vec!["agent-060", "agent-025"]);
}

#[test]
fn thousand_cursor_steps_stay_within_tight_cpu_budget_and_o1_probes() {
    let sessions = fleet(200);
    let mut cursor = ExplorerCursor::new();
    let mut coalescer = LivePreviewCoalescer::default();
    let mut current = sessions[0].clone();
    let mut probes = 0usize;
    let mut now = Duration::ZERO;

    let started = Instant::now();
    for step_idx in 0..1_000 {
        let delta = if (step_idx / 199) % 2 == 0 { 1 } else { -1 };
        let idx = cursor
            .step(sessions.len(), &current, delta, |i, s| {
                probes += 1;
                sessions[i] == s
            })
            .expect("valid index");
        current = sessions[idx].clone();
        now += Duration::from_millis(16);
        coalescer.schedule(&current, now, true, "agent-000");
    }
    let elapsed = started.elapsed();

    // 1,000 steps must stay far below 50ms total (< 0.05ms/step).
    assert!(
        elapsed < Duration::from_millis(50),
        "1,000 cursor steps took {:?}, exceeding 50ms budget",
        elapsed
    );
    // O(1) cache hits mean ~1 probe per step instead of ~100,000 linear probes.
    assert!(
        probes <= 1_005,
        "expected O(1) probes (~1,000) for 1,000 consecutive steps, did {probes}"
    );
    // 5 full sweeps of 199 steps -> ends at index 199 - 4 = 195? Let's verify exact math:
    // 0..199 (+1 -> 199), 199..398 (-1 -> 0), 398..597 (+1 -> 199), 597..796 (-1 -> 0),
    // 796..995 (+1 -> 199), 995..1000 (-1 x5 -> 194).
    assert_eq!(cursor.index(), Some(194));
    assert_eq!(current, "agent-194");
}

#[test]
fn explicit_enter_cancel_and_generation_guard_prevent_stale_preview() {
    let sessions = fleet(200);
    let mut cursor = ExplorerCursor::new();
    let mut coalescer = LivePreviewCoalescer::default();

    let mut current = sessions[0].clone();
    let mut now = Duration::from_millis(100);
    for _ in 0..15 {
        now += Duration::from_millis(20);
        let idx = cursor
            .step(sessions.len(), &current, 1, |i, s| sessions[i] == s)
            .unwrap();
        current = sessions[idx].clone();
        assert!(coalescer.schedule(&current, now, true, "agent-000"));
    }
    let stale_gen = coalescer.generation();
    assert_eq!(coalescer.pending_session(), Some("agent-015"));

    // User presses Enter (or clicks another chat) before 90ms debounce expires.
    assert!(coalescer.cancel());
    assert_eq!(coalescer.pending_session(), None);
    assert_eq!(coalescer.take_if_generation(stale_gen), None);
    assert_eq!(coalescer.poll_due(now + Duration::from_secs(1)), None);

    // Turning live preview off cancels any armed timer immediately.
    now += Duration::from_millis(10);
    assert!(coalescer.schedule("agent-020", now, true, "agent-015"));
    let gen_before_off = coalescer.generation();
    assert!(!coalescer.schedule("agent-021", now + Duration::from_millis(10), false, "agent-015"));
    assert_eq!(coalescer.pending_session(), None);
    assert_eq!(coalescer.take_if_generation(gen_before_off), None);

    // Skipping pair rooms and already-selected sessions cancels pending previews.
    assert!(coalescer.schedule("agent-022", now + Duration::from_millis(20), true, "agent-015"));
    assert!(!coalescer.schedule("pair:a:b", now + Duration::from_millis(30), true, "agent-015"));
    assert_eq!(coalescer.pending_session(), None);

    assert!(coalescer.schedule("agent-023", now + Duration::from_millis(40), true, "agent-015"));
    assert!(!coalescer.schedule("agent-015", now + Duration::from_millis(50), true, "agent-015"));
    assert_eq!(coalescer.pending_session(), None);
}

#[test]
fn cursor_handles_empty_single_boundaries_and_external_reorder() {
    let mut cursor = ExplorerCursor::new();

    // Empty list: zero panics across all operations.
    assert_eq!(cursor.step(0, "", 1, |_, _| false), None);
    assert_eq!(cursor.step(0, "agent-000", -1, |_, _| false), None);
    assert_eq!(cursor.step_wrapping(0, "agent-000", 1, |_, _| false), None);
    assert_eq!(cursor.jump_top(0), None);
    assert_eq!(cursor.jump_bottom(0), None);

    // Single-item list: stays at 0 without panicking.
    let single = fleet(1);
    assert_eq!(cursor.step(1, "", 1, |i, s| single[i] == s), Some(0));
    assert_eq!(cursor.step(1, "agent-000", 1, |i, s| single[i] == s), Some(0));
    assert_eq!(cursor.step(1, "agent-000", -1, |i, s| single[i] == s), Some(0));
    assert_eq!(cursor.jump_top(1), Some(0));
    assert_eq!(cursor.jump_bottom(1), Some(0));

    // Boundary clamping on a 200-item roster.
    let mut sessions = fleet(200);
    assert_eq!(cursor.jump_top(sessions.len()), Some(0));
    assert_eq!(
        cursor.step(sessions.len(), "agent-000", -1, |i, s| sessions[i] == s),
        Some(0)
    );
    assert_eq!(
        cursor.step(sessions.len(), "agent-000", -50, |i, s| sessions[i] == s),
        Some(0)
    );
    assert_eq!(cursor.jump_bottom(sessions.len()), Some(199));
    assert_eq!(
        cursor.step(sessions.len(), "agent-199", 1, |i, s| sessions[i] == s),
        Some(199)
    );
    assert_eq!(
        cursor.step(sessions.len(), "agent-199", 50, |i, s| sessions[i] == s),
        Some(199)
    );

    // Wrap-around stepping at boundaries.
    assert_eq!(
        cursor.step_wrapping(sessions.len(), "agent-199", 1, |i, s| sessions[i] == s),
        Some(0)
    );
    assert_eq!(
        cursor.step_wrapping(sessions.len(), "agent-000", -1, |i, s| sessions[i] == s),
        Some(199)
    );

    // External list reorder: stale hint still resolves accurately.
    cursor.set_hint(Some(10));
    sessions.swap(10, 145);
    assert_eq!(
        cursor.step(sessions.len(), "agent-010", 1, |i, s| sessions[i] == s),
        Some(146)
    );
    assert_eq!(cursor.index(), Some(146));
}
