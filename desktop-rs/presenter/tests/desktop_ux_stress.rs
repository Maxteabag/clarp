//! Comprehensive automated Desktop UI/UX stress-test suite with deterministic
//! latency and allocation/call-count budgets across all five core interactive
//! hot paths:
//!
//! 1. Explorer 200-chat 60Hz held-down key-repeat burst with `livePreview = true`
//! 2. 1,000-turn transcript + 250-delta live streaming burst
//! 3. Quick Summon / Command Palette (`Ctrl+K`) 200-chat + full catalogue rapid typing burst
//! 4. Rapid 100-cycle pane/chat switch + `RefreshPlan` dirty-flag coalescing
//! 5. Modal Vim + hierarchical keymap 5,000-event input storm (`clarp-input`)

use std::collections::HashSet;
use std::time::{Duration, Instant};

use clarp_core::json::Object;
use clarp_core::live::LiveView;
use clarp_core::presentation::GROUPED;
use clarp_core::protocol::{Agent, Message, display_name};
use clarp_engine::Change;
use clarp_input::keymap::{self, Facts, Overrides, Presses};
use clarp_input::vim::{Normal, Outcome, Region};
use clarp_presenter::catalogue::{self, Entry, settings_entries};
use clarp_presenter::explorer_nav::{
    ExplorerCursor, LIVE_PREVIEW_DEBOUNCE, LivePreviewCoalescer,
};
use clarp_presenter::live::{self, Pacer};
use clarp_presenter::ports::{LiveDataPort, QuickSummonDataPort};
use clarp_presenter::quick_summon;
use clarp_presenter::refresh::RefreshPlan;
use serde_json::{Value, json};

fn percentile_us(samples_us: &mut [u128], pct: f64) -> f64 {
    if samples_us.is_empty() {
        return 0.0;
    }
    samples_us.sort_unstable();
    let idx = (((samples_us.len() - 1) as f64) * pct).round() as usize;
    samples_us[idx.min(samples_us.len() - 1)] as f64 / 1000.0
}

fn format_stats(label: &str, samples_us: &mut [u128], total: Duration) -> (f64, f64, f64) {
    let p50 = percentile_us(samples_us, 0.50);
    let p99 = percentile_us(samples_us, 0.99);
    let max = percentile_us(samples_us, 1.00);
    let total_ms = total.as_secs_f64() * 1000.0;
    eprintln!(
        "[stress] {label}: n={} total={total_ms:.2}ms p50={p50:.3}ms p99={p99:.3}ms max={max:.3}ms",
        samples_us.len()
    );
    (p50, p99, total_ms)
}

// ---- 1. Explorer 200-chat 60Hz held-down key-repeat burst -------------------

#[test]
fn stress_01_explorer_200_chat_60hz_key_repeat_and_live_preview() {
    let sessions: Vec<String> = (0..200).map(|i| format!("agent-{i:03}")).collect();
    let mut cursor = ExplorerCursor::new();
    let mut coalescer = LivePreviewCoalescer::default();

    let mut current = sessions[0].clone();
    let mut selected = sessions[0].clone();
    let mut preview_fires = Vec::new();
    let mut now = Duration::ZERO;
    let tick_60hz = Duration::from_micros(16_667);

    // 120 held-down key-repeat steps at 60Hz (~2s).
    for _ in 0..120 {
        now += tick_60hz;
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

    assert!(
        preview_fires.is_empty(),
        "live preview must not fire mid-burst during 60Hz repeat: {preview_fires:?}"
    );

    // Settle after debounce window: fires once for final row.
    now += LIVE_PREVIEW_DEBOUNCE;
    if let Some(target) = coalescer.poll_due(now) {
        selected = target.clone();
        preview_fires.push(target);
    }
    assert!(
        preview_fires.len() <= 2,
        "expected <= 2 coalesced previews, got {}",
        preview_fires.len()
    );
    assert_eq!(preview_fires, vec!["agent-120"]);
    assert_eq!(selected, "agent-120");

    // 1,000-step cursor sweep budget (< 50ms total, O(1) cached probes).
    let mut probes = 0usize;
    let mut samples_us = Vec::with_capacity(1_000);
    let total_start = Instant::now();
    for step_idx in 0..1_000 {
        let step_start = Instant::now();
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
        samples_us.push(step_start.elapsed().as_micros());
    }
    let total = total_start.elapsed();
    format_stats("explorer_1000_steps_200_chats", &mut samples_us, total);

    assert!(
        total < Duration::from_millis(50),
        "1,000 explorer steps took {:?}, exceeding 50ms budget",
        total
    );
    assert!(
        probes <= 1_010,
        "expected O(1) cached cursor probes (~1,000), saw {probes}"
    );
}

// ---- 2. 1,000-turn transcript + 250-delta live streaming burst --------------

struct StressLivePort {
    view: LiveView,
    agent: Agent,
    rows: Vec<Message>,
    conversation_mode: bool,
}

impl LiveDataPort for StressLivePort {
    fn live_active(&self, _session: &str) -> bool {
        true
    }
    fn live_view(&self, _session: &str) -> Option<&LiveView> {
        Some(&self.view)
    }
    fn tool_explanations_enabled(&self, _session: &str) -> bool {
        true
    }
    fn chat_activity_mode(&self, _session: &str) -> i32 {
        GROUPED
    }
    fn chat_main_turn_line(&self, _session: &str) -> Option<String> {
        None
    }
    fn conversation_coordination_hidden(&self, _session: &str) -> bool {
        false
    }
    fn chat_view_conversation(&self, _session: &str) -> bool {
        self.conversation_mode
    }
    fn find_agent(&self, _session: &str) -> Option<&Agent> {
        Some(&self.agent)
    }
    fn conversation_rows(&self, _session: &str) -> Option<&[Message]> {
        Some(&self.rows)
    }
    fn narrator_active(&self) -> bool {
        false
    }
    fn explanation_for(&self, _session: &str, _tool: &Object) -> String {
        String::new()
    }
    fn log_turn_summary(&self) -> bool {
        true
    }
    fn read_into(&self) -> bool {
        true
    }
}

fn build_1000_message_transcript() -> Vec<Message> {
    let mut rows = Vec::with_capacity(1_000);
    for turn in 0..500 {
        let trace = format!("trace-{turn:04}");
        let ts_user = format!("2026-12-01T10:{:02}:{:02}Z", (turn / 30) % 60, (turn * 2) % 60);
        let ts_asst = format!(
            "2026-12-01T10:{:02}:{:02}Z",
            (turn / 30) % 60,
            (turn * 2 + 1) % 60
        );
        rows.push(Message {
            id: format!("msg-u-{turn:04}"),
            role: "user".into(),
            text: format!("Question {turn}: inspect module_{turn} and summarize latency."),
            display_text: format!("Question {turn}: inspect module_{turn} and summarize latency."),
            timestamp: ts_user,
            trace_id: trace.clone(),
            view: "conversation".into(),
            ..Message::default()
        });
        let body = if turn % 5 == 0 {
            format!(
                "## Summary {turn}\n\nChecked `module_{turn}` and confirmed **zero** stalls.\n\n```rust\nlet latency_us = {};\n```\n",
                120 + turn
            )
        } else {
            format!(
                "Turn {turn} complete: updated handler_{turn} and verified steady throughput."
            )
        };
        rows.push(Message {
            id: format!("msg-a-{turn:04}"),
            role: "assistant".into(),
            text: body.clone(),
            display_text: body,
            timestamp: ts_asst,
            trace_id: trace,
            phase: "final".into(),
            view: "conversation".into(),
            session_rows: Some(2),
            ..Message::default()
        });
    }
    rows
}

#[test]
fn stress_02_thousand_turn_transcript_and_250_delta_streaming_burst() {
    clarp_engine::blocks::clear_caches();
    let rows = build_1000_message_transcript();
    assert_eq!(rows.len(), 1_000);

    let mut view = LiveView::default();
    let snapshot = json!({
        "epoch": "e1",
        "lseq": 1,
        "server_now_ms": 1_765_000_000_000i64,
        "activity": {
            "state": "responding",
            "turn_started_ms": 1_765_000_000_000i64
        },
        "turn": {
            "turn_id": "trace-live-0500",
            "status": "running",
            "started_at_ms": 1_765_000_000_000i64
        },
        "items": [
            {
                "id": "item-tool-1",
                "turn_id": "trace-live-0500",
                "kind": "tool",
                "status": "completed",
                "ordinal": 1,
                "rev": 2,
                "started_at_ms": 1_765_000_000_050i64,
                "ended_at_ms": 1_765_000_000_250i64,
                "tool": {
                    "name": "Read",
                    "call_id": "call-live-1",
                    "category": "read",
                    "label": "src/main.rs"
                }
            },
            {
                "id": "item-msg-1",
                "turn_id": "trace-live-0500",
                "kind": "message",
                "status": "running",
                "phase": "final",
                "row_id": "row-live-500",
                "ordinal": 2,
                "rev": 1,
                "started_at_ms": 1_765_000_000_300i64,
                "text": "Starting streaming response:\n\n"
            }
        ]
    });
    view.apply_snapshot(snapshot.as_object().expect("snapshot object"));

    let mut port = StressLivePort {
        view,
        agent: Agent {
            session: "stress-chat".into(),
            persona: "Stress".into(),
            busy: true,
            turn_started_at: Some(1_765_000_000_000i64),
            ..Agent::default()
        },
        rows,
        conversation_mode: false,
    };

    let expanded = HashSet::new();
    let mut pacer = Pacer::default();
    let mut samples_us = Vec::with_capacity(250);
    let mut committed_len = 0usize;
    let total_start = Instant::now();

    for delta_idx in 0..250i64 {
        let tick_start = Instant::now();
        let chunk = if delta_idx % 20 == 19 {
            format!(" sentence {delta_idx} complete.\n\nParagraph {} begins:", delta_idx / 20 + 2)
        } else {
            format!(" token_{delta_idx}")
        };
        let event = json!({
            "epoch": "e1",
            "lseq": 2 + delta_idx,
            "server_now_ms": 1_765_000_000_300i64 + delta_idx * 16,
            "ops": [{
                "op": "append",
                "id": "item-msg-1",
                "rev": 2 + delta_idx,
                "field": "text",
                "chunk": chunk
            }]
        });
        let effects = port
            .view
            .apply_event(event.as_object().expect("event object"));
        assert!(effects.is_empty(), "delta {delta_idx} must not request snapshot");

        let now_ms = 1_765_000_000_300i64 + delta_idx * 16;
        let presented = live::present_unpaced(
            &port,
            "stress-chat",
            &port.rows,
            &expanded,
            now_ms,
            "Ctrl+.",
        )
        .expect("live presented");
        let _status = live::status_line(&port, "stress-chat", now_ms, "Ctrl+.");

        for entry in &presented.entries {
            let _sig = live::signature(entry);
            if entry.kind == clarp_core::live_present::Kind::Message {
                let visible = pacer.visible(&entry.key, &entry.text, true);
                let commit = clarp_core::stream_text::commit_point(visible);
                if commit > committed_len {
                    let _fresh = clarp_engine::blocks::blocks(&visible[committed_len..commit]);
                    committed_len = commit;
                }
                let _tail = clarp_engine::blocks::blocks(&visible[commit..]);
            }
        }
        samples_us.push(tick_start.elapsed().as_micros());
    }
    let total = total_start.elapsed();
    let (_p50, p99, _total_ms) =
        format_stats("streaming_250_deltas_over_1000_rows", &mut samples_us, total);

    // Also measure warm 1,000-row Markdown block cache pass (zero cache thrashing).
    for row in &port.rows {
        let _ = clarp_engine::blocks::blocks(&row.text);
    }
    let warm_start = Instant::now();
    let mut total_blocks = 0usize;
    for row in &port.rows {
        total_blocks += clarp_engine::blocks::blocks(&row.text).len();
    }
    let warm_elapsed = warm_start.elapsed();
    eprintln!(
        "[stress] blocks_warm_1000_rows: total={:.2}ms blocks={total_blocks}",
        warm_elapsed.as_secs_f64() * 1000.0
    );

    // Also verify Conversation-view projection + history fold once over 1,000 rows.
    let hist_start = Instant::now();
    let _proj = clarp_core::chat_view::project(&port.rows, &expanded);
    let _folded = live::history(&port, "stress-chat", &port.rows, &expanded, None);
    let hist_elapsed = hist_start.elapsed();
    eprintln!(
        "[stress] history_fold_and_project_1000_rows: total={:.2}ms",
        hist_elapsed.as_secs_f64() * 1000.0
    );

    assert!(
        p99 < 5.0,
        "streaming delta p99 {p99:.3}ms exceeded 5.0ms budget (60fps ceiling 16.6ms)"
    );
    assert!(
        warm_elapsed < Duration::from_millis(50),
        "warm 1,000-row blocks pass took {:?}, exceeding 50ms budget",
        warm_elapsed
    );
}

// ---- 3. Quick Summon / Command Palette 200-chat rapid typing burst ----------

struct StressQuickSummonPort {
    selected: String,
    agents: Vec<Agent>,
    backends: Vec<Value>,
}

impl QuickSummonDataPort for StressQuickSummonPort {
    fn selected_session(&self) -> &str {
        &self.selected
    }
    fn roster_agents(&self) -> &[Agent] {
        &self.agents
    }
    fn quick_start_backend(&self) -> String {
        String::new()
    }
    fn backend_options(&self) -> Vec<Value> {
        self.backends.clone()
    }
}

fn build_200_agents() -> Vec<Agent> {
    let roles = [
        "Architect",
        "Reviewer",
        "Debugger",
        "Planner",
        "Builder",
        "Triage",
        "Researcher",
        "Writer",
    ];
    let states = ["idle", "thinking", "tool", "idle", "idle"];
    (0..200)
        .map(|i| Agent {
            session: format!("agent-{i:03}"),
            persona: format!("{} {:03}", roles[i % roles.len()], i),
            backend: if i % 2 == 0 { "claude" } else { "codex" }.into(),
            working_directory: format!("/workspace/project-{}", i % 20),
            latest_state: states[i % states.len()].into(),
            last_activity: 1_765_000_000 + (i as i64) * 37,
            unread: i % 7 == 0,
            ..Agent::default()
        })
        .collect()
}

fn filter_agents_palette<'a>(agents: &'a [Agent], query: &str) -> Vec<&'a Agent> {
    let needle = query.trim().to_lowercase();
    let mut hits: Vec<(u8, &Agent)> = agents
        .iter()
        .filter(|agent| {
            needle.is_empty()
                || clarp_presenter::settings::contains_ignore_case(display_name(agent), &needle)
                || clarp_presenter::settings::contains_ignore_case(&agent.session, &needle)
                || clarp_presenter::settings::contains_ignore_case(
                    &agent.working_directory,
                    &needle,
                )
        })
        .map(|agent| {
            let rank = if needle.is_empty() {
                0
            } else {
                clarp_core::roster::switcher_rank(display_name(agent), &agent.session, &needle)
            };
            (rank, agent)
        })
        .collect();
    hits.sort_by_key(|(rank, _)| *rank);
    hits.into_iter().map(|(_, a)| a).collect()
}

#[test]
fn stress_03_quick_summon_and_command_palette_200_chat_rapid_typing() {
    let agents = build_200_agents();
    let port = StressQuickSummonPort {
        selected: "agent-042".into(),
        agents: agents.clone(),
        backends: vec![json!({"id": "claude"}), json!({"id": "codex"})],
    };
    let recent: Vec<String> = (0..12).map(|i| format!("agent-{:03}", i * 11)).collect();
    let all_entries: Vec<Entry> = catalogue::ENTRIES
        .iter()
        .chain(settings_entries::ALL.iter())
        .copied()
        .collect();
    assert!(
        all_entries.len() >= 100,
        "expected full command + settings catalogue, got {}",
        all_entries.len()
    );

    let queries = [
        "s",
        "sp",
        "spl",
        "spli",
        "split",
        "split r",
        "split ri",
        "d",
        "da",
        "dar",
        "dark",
        "a",
        "ag",
        "age",
        "agen",
        "agent-1",
        "agent-14",
        "agent-142",
        "colapse",
        "backgroun",
    ];
    assert_eq!(queries.len(), 20);

    let mut samples_us = Vec::with_capacity(queries.len());
    let total_start = Instant::now();
    for query in queries {
        let key_start = Instant::now();
        let ranked_entries = catalogue::rank_entries(&all_entries, query);
        let matched_agents = filter_agents_palette(&agents, query);
        let targets = quick_summon::build_targets(&port, &recent);
        assert!(!targets.is_empty());
        if query == "split ri" {
            assert_eq!(ranked_entries.first().map(|e| e.id), Some("split-right"));
        }
        if query == "agent-142" {
            assert_eq!(
                matched_agents.first().map(|a| a.session.as_str()),
                Some("agent-142")
            );
        }
        if query == "colapse" {
            assert!(!ranked_entries.is_empty(), "typo query should still match");
        }
        samples_us.push(key_start.elapsed().as_micros());
    }
    let total = total_start.elapsed();
    let (_p50, p99, _total_ms) =
        format_stats("palette_20_keystrokes_200_chats_full_cat", &mut samples_us, total);

    assert!(
        p99 < 2.0,
        "palette rapid typing p99 {p99:.3}ms exceeded 2.0ms budget"
    );
}

// ---- 4. Rapid 100-cycle pane/chat switch + RefreshPlan dirty coalescing -----

#[test]
fn stress_04_rapid_100_cycle_pane_chat_switch_and_refresh_coalescing() {
    let sessions: Vec<String> = (0..10).map(|i| format!("pane-chat-{i:02}")).collect();
    let mut samples_us = Vec::with_capacity(100);
    let mut rooms_rebuilds = 0usize;
    let mut archived_rebuilds = 0usize;
    let mut full_list_rebuilds = 0usize;
    let mut look_rebuilds = 0usize;
    let mut settings_rebuilds = 0usize;

    let total_start = Instant::now();
    for cycle in 0..100 {
        let cycle_start = Instant::now();
        let active = &sessions[cycle % sessions.len()];
        let other = &sessions[(cycle + 3) % sessions.len()];

        // Rapid burst of pane switch + chat selection + background streaming ticks.
        let batch = [
            Change::Panes,
            Change::Selection,
            Change::Live(other.clone()),
            Change::Conversation(other.clone()),
            Change::Live(active.clone()),
        ];
        let plan = RefreshPlan::classify(&batch, active, false);
        assert!(plan.selection);
        assert!(plan.selected_name);
        assert!(plan.hints_for_pane);
        assert!(!plan.look_prefs);
        assert!(!plan.settings_page);
        assert!(!plan.updates_surface);
        assert!(!plan.teams_surface);
        assert!(!plan.profile_surface);
        assert!(!plan.publications_surface);

        if plan.needs_rooms_rebuild(&batch, active, false, false) {
            rooms_rebuilds += 1;
        }
        if plan.needs_archived_rebuild(&batch, false, false) {
            archived_rebuilds += 1;
        }
        if plan.chats_changed && !plan.selection_only_chats(&batch) {
            full_list_rebuilds += 1;
        }
        if plan.look_prefs {
            look_rebuilds += 1;
        }
        if plan.settings_page {
            settings_rebuilds += 1;
        }

        // Background-only Conversation/Live burst must NOT touch artifacts_panel or chrome.
        let bg_batch = [
            Change::Live(other.clone()),
            Change::Conversation(other.clone()),
        ];
        let bg_plan = RefreshPlan::classify(&bg_batch, active, false);
        assert!(!bg_plan.artifacts_panel);
        assert!(!bg_plan.connection_chrome);
        assert!(!bg_plan.chats_changed);
        assert!(!bg_plan.hints_for_pane);

        // Coalescing multiple plans preserves union of dirty bits without losing portraits_only safety.
        let mut merged = RefreshPlan::default();
        merged.merge(bg_plan);
        merged.merge(plan);
        assert_eq!(merged, plan);

        samples_us.push(cycle_start.elapsed().as_micros());
    }
    let total = total_start.elapsed();
    format_stats("pane_chat_switch_100_cycles_refresh_plan", &mut samples_us, total);

    assert_eq!(rooms_rebuilds, 0, "normal chat switching must not rebuild rooms");
    assert_eq!(archived_rebuilds, 0, "normal chat switching must not rebuild archive");
    assert_eq!(
        full_list_rebuilds, 0,
        "selection-only chat switches must use in-place selection patch"
    );
    assert_eq!(look_rebuilds, 0);
    assert_eq!(settings_rebuilds, 0);
    assert!(
        total < Duration::from_millis(20),
        "100 pane/chat switch refresh plans took {:?}, exceeding 20ms budget",
        total
    );
}

// ---- 5. Modal Vim + hierarchical keymap 5,000-event input storm -------------

#[test]
fn stress_05_vim_and_hierarchical_keymap_5000_event_input_storm() {
    let mut vim = Normal::default();
    let mut presses = Presses::default();
    let overrides = Overrides::default();
    let facts = Facts {
        attention: true,
        agent: true,
        rows: true,
        can_send: true,
        busy: true,
        playing: false,
        behind: true,
        folds: true,
        artifacts: true,
        artifact: false,
        layout_warning: false,
        work: true,
        queued: true,
    };

    // Repeating 25-event script exercising counts, multi-key chords, leader
    // sequences, invalid chords, Escape recovery, and hierarchical keymap lookups.
    let script: &[(&str, Region, &str)] = &[
        ("J", Region::Chat, "pane"),
        ("K", Region::Chat, "pane"),
        ("1", Region::Chat, "pane"),
        ("2", Region::Chat, "pane"),
        ("J", Region::Chat, "pane"),
        ("G", Region::Chat, "pane"),
        ("G", Region::Chat, "pane"),
        ("Space", Region::Chat, "pane"),
        ("W", Region::Chat, "pane"),
        ("V", Region::Chat, "pane"),
        ("Space", Region::Chat, "pane"),
        ("Space", Region::Chat, "pane"),
        ("Z", Region::Chat, "pane"),
        ("O", Region::Chat, "pane"),
        ("Z", Region::Chat, "pane"),
        ("Q", Region::Chat, "pane"), // invalid chord -> cancels cleanly
        ("Space", Region::Explorer, "sidebar"),
        ("Escape", Region::Explorer, "sidebar"), // Escape cancels pending leader
        ("J", Region::Explorer, "sidebar"),
        ("K", Region::Explorer, "sidebar"),
        ("Ctrl+K", Region::Chat, "pane"),
        ("Ctrl+J", Region::Chat, "composer"),
        ("Ctrl+E", Region::Chat, "composer"),
        ("Ctrl+H", Region::Explorer, "sidebar"),
        ("Right", Region::Explorer, "sidebar"),
    ];

    let base_time = Instant::now();
    let window = Duration::from_millis(300);
    let mut samples_us = Vec::with_capacity(5_000);
    let mut ran_actions = 0usize;
    let total_start = Instant::now();

    for i in 0..5_000 {
        let ev_start = Instant::now();
        let (chord, region, state) = script[i % script.len()];
        let outcome = vim.feed(region, chord, false);
        match outcome {
            Outcome::Run { .. } => ran_actions += 1,
            Outcome::Pass => {
                if keymap::action_for(state, chord, &overrides, facts).is_some() {
                    ran_actions += 1;
                }
                let now = base_time + Duration::from_millis((i as u64) * 50);
                if presses.press(chord, now, window, false)
                    && keymap::double_action(state, chord, &overrides, facts).is_some()
                {
                    ran_actions += 1;
                }
            }
            Outcome::Pending | Outcome::Cancelled => {}
        }
        samples_us.push(ev_start.elapsed().as_micros());
    }
    let total = total_start.elapsed();
    format_stats("vim_keymap_5000_event_storm", &mut samples_us, total);

    // Ensure Escape always leaves zero stuck pending state.
    let _ = vim.feed(Region::Chat, "Escape", false);
    assert!(!vim.pending(), "Escape must clear any pending chord or count");
    assert!(ran_actions > 2_000, "expected > 2,000 dispatched actions, got {ran_actions}");
    assert!(
        total < Duration::from_millis(25),
        "5,000-event Vim + keymap input storm took {:?}, exceeding 25ms budget",
        total
    );
}
