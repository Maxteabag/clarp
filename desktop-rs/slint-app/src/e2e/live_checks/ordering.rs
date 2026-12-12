//! Row order and scroll position as live turns settle, receive queued
//! messages, or keep running after newer prompts appear in the log.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use serde_json::json;

use super::{
    REAL_ANSWER_ROW, REAL_FAILED, REAL_FOLD, Stage, activity_rows, anchor_moved, anchor_now,
    app_now, check, control, last_row_visible, live_row, live_rows, place_of, report, rows,
    shot, status, titles,
};
use crate::headless;

const REAL_PROMPT: &str = "u-clarp-admin-23071c64bf0fc449";
const REAL_ANSWER: &str = "live:cl:msg_011CffFaGNXmnoVdTuwgSXcv:0";
const ANCHOR_NEXT: &str = "u-anchor-next";
const ANCHOR_QUEUED: &str = "u-anchor-queued";
const ANCHOR_TURN: &str = "tr-anchor-2";
const ANCHOR_TOOL: &str = "live:x:anchor-1";
/// A step the turn began after reading ANCHOR_QUEUED.
const ANCHOR_TOOL_AFTER: &str = "live:x:anchor-2";
/// 2026-10-03T11:49:30Z, when the next message was written.
const ANCHOR_STARTED: i64 = 1791028170000;

const STALE_THIRD: &str = "u-stale-third";
/// 2026-10-05T11:30:35.907Z, when the third prompt was written.
const STALE_THIRD_MS: i64 = 1791199835907;
const STALE_LAST: &str = "live:cl:msg_c3:0";
const STALE_NEWEST: &str = "live:cl:msg_c4:0";
/// The stale turn as it must read: each prompt above what started after it.
const STALE_ORDER: [&str; 9] = [
    "u-stale-first",
    "live:cl:toolu_a1",
    "live:cl:toolu_a3",
    "u-stale-second",
    "live:cl:msg_b1:0",
    "msg-b4",
    STALE_THIRD,
    "live:cl:toolu_c2",
    STALE_LAST,
];

/// Where each row (by id or live key) shows in the window.
fn anchor_order(ids: &[&str]) -> Vec<Option<usize>> {
    let shown = rows(&crate::window().expect("window"));
    ids.iter().map(|id| shown.iter().position(|r| r.id == *id || r.live.key == *id)).collect()
}

fn in_order(order: &[Option<usize>]) -> bool {
    order.iter().all(Option::is_some) && order.windows(2).all(|w| w[0] < w[1])
}

/// Row sync counters and the visible anchor before the next Host update.
type AnchorSnapshot = ((usize, usize), Option<(String, f32)>);

pub(super) fn stages(out: String) -> Vec<Stage> {
    let (out11, out12, out13) = (out.clone(), out.clone(), out.clone());
    let (out15, out16) = (out.clone(), out.clone());
    let out17 = out.clone();
    let (out22, out23, out24) = (out.clone(), out.clone(), out);
    let retiring: Rc<RefCell<AnchorSnapshot>> = Rc::default();
    let (retiring1, retiring2) = (retiring.clone(), retiring);
    let landing: Rc<RefCell<AnchorSnapshot>> = Rc::default();
    let (landing1, landing2) = (landing.clone(), landing);
    let stale: Rc<RefCell<(usize, usize)>> = Rc::default();
    let (stale1, stale2) = (stale.clone(), stale);
    vec![
        ("anchor listed", Box::new(move |app, _window, _| {
            if app.engine.borrow().roster().find("anchor").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("anchor");
            true
        })),
        ("anchor settled", Box::new(move |app, _window, elapsed| {
            let open = app.engine.borrow().selected_session() == "anchor" && app.engine.borrow().conversation("anchor").is_some_and(|c| c.index_of(REAL_ANSWER_ROW).is_some());
            if !open || live_row(REAL_FOLD).is_none() || elapsed < Duration::from_millis(600) {
                return false;
            }
            check(titles() == ["Worked for 16s · 1 tool", "Ran sleep 60", ""], &format!("settled, before its rows land: the fold, the failed tool, the answer: {:?}", titles()));
            // The next message, sent after the turn settled.
            control("/__control/upsert", &json!({"session": "anchor", "turns": [{"id": ANCHOR_NEXT, "role": "user", "text": "And now the next step.", "timestamp": "2026-10-03T11:49:30.000Z", "trace_id": ANCHOR_TURN}]})).is_ok()
        })),
        ("anchor message", Box::new(move |app, _window, elapsed| {
            if !app.engine.borrow().conversation("anchor").is_some_and(|c| c.index_of(ANCHOR_NEXT).is_some()) || elapsed < Duration::from_millis(600) {
                return false;
            }
            let order = anchor_order(&[REAL_PROMPT, REAL_FOLD, &format!("live:{REAL_FAILED}"), REAL_ANSWER, ANCHOR_NEXT]);
            check(in_order(&order), &format!("the new message is below the settled turn: prompt, fold, failed tool, answer, message: {order:?}"));
            shot(&out11, "live-10-anchor-message");
            *landing1.borrow_mut() = (crate::view::sync_stats(), anchor_now());
            control("/__control/live-load", &json!({"session": "anchor", "fixture": "live-real-settled-turn.json", "part": "held"})).is_ok()
        })),
        ("anchor landed", Box::new(move |app, _window, elapsed| {
            let landed = app.engine.borrow().conversation("anchor").is_some_and(|c| c.index_of("msg-9dc44519ed4e93bcff29").is_some() && c.rows().iter().all(|r| r.kind != "live"));
            if !landed || elapsed < Duration::from_millis(800) {
                return false;
            }
            let order = anchor_order(&[REAL_PROMPT, REAL_FOLD, &format!("live:{REAL_FAILED}"), REAL_ANSWER_ROW, ANCHOR_NEXT]);
            check(in_order(&order), &format!("the rows landing after the message move nothing: {order:?}"));
            let shown = rows(&crate::window().expect("window"));
            check(shown.iter().all(|r| r.id != "msg-9dc44519ed4e93bcff29" && r.id != "msg-d28c2b3f8a1150792e60"), "the tool rows are not shown again");
            let ((_, inserted_before), place) = landing2.borrow().clone();
            check(crate::view::sync_stats().1 == inserted_before, &format!("taken over in place: no row inserted ({inserted_before} → {})", crate::view::sync_stats().1));
            match place {
                Some(place) => {
                    let (still, detail) = anchor_moved(&place);
                    check(still, &format!("and nothing on screen moved: {detail}"));
                }
                None => check(false, "the place on screen was recorded"),
            }
            shot(&out12, "live-11-anchor-landed");
            *retiring1.borrow_mut() = (crate::view::sync_stats(), place_of(ANCHOR_NEXT));
            // The next turn starts (the message's): the settled turn retires.
            let started = ANCHOR_STARTED;
            control("/__control/live-event", &json!({"session": "anchor", "event": {"conv": "c-probe", "server_now_ms": started + 2_000, "ops": [
                {"op": "turn", "conv": "c-probe", "turn": {"turn_id": ANCHOR_TURN, "status": "running", "started_at_ms": started, "ended_at_ms": null, "worked_ms": null, "tool_count": 1}},
                {"op": "upsert", "conv": "c-probe", "id": "x:anchor-1", "kind": "tool", "rev": 1, "item": {"id": "x:anchor-1", "kind": "tool", "rev": 1, "conv": "c-probe", "turn_id": ANCHOR_TURN,
                    "status": "running", "ordinal": 20, "started_at_ms": started + 1_000, "ended_at_ms": null,
                    "tool": {"name": "Bash", "call_id": "anchor-1", "category": "exec", "label": "make test", "command": "make test"}}},
            ]}}))
            .is_ok()
        })),
        ("anchor next turn", Box::new(move |_, _window, elapsed| {
            if live_row(ANCHOR_TOOL).is_none() || elapsed < Duration::from_millis(600) {
                return false;
            }
            let fold = live_row(REAL_FOLD).unwrap_or_default();
            check(fold.live.title == "Worked for 16s · 1 tool" && !fold.live.expanded, &format!("the retired turn keeps ONE fold row in history: {:?}", fold.live.title));
            check(live_rows().iter().filter(|r| r.live.kind == "fold").count() == 1, "one fold");
            check(live_row(&format!("live:{REAL_FAILED}")).is_some_and(|r| r.live.status == "failed"), "its failed tool stays in view");
            check(activity_rows().is_empty(), &format!("its tool rows are not shown as 'Show · 1 tool call': {:?}", activity_rows()));
            let order = anchor_order(&[REAL_PROMPT, REAL_FOLD, &format!("live:{REAL_FAILED}"), REAL_ANSWER_ROW, ANCHOR_NEXT, ANCHOR_TOOL]);
            check(in_order(&order), &format!("strict order: the earlier turn folded, the message, the new turn: {order:?}"));
            let ((_, inserted_before), place) = retiring2.borrow().clone();
            check(crate::view::sync_stats().1 == inserted_before + 1, &format!("the fold stays in place: only the new tool row inserted ({inserted_before} → {})", crate::view::sync_stats().1));
            match place {
                Some(place) => {
                    let (still, detail) = anchor_moved(&place);
                    check(still, &format!("nothing above the new turn moved: {detail}"));
                }
                None => check(false, "the message's place on screen was recorded"),
            }
            shot(&out15, "live-14-anchor-retired-folded");
            app_now().focus_transcript();
            *app_now().artifact_cursor.borrow_mut() = REAL_FOLD.to_owned();
            true
        })),
        ("anchor on the fold", Box::new(move |app, _window, elapsed| {
            if crate::artifacts_view::selected(app).as_deref() != Some(REAL_FOLD) || elapsed < Duration::from_millis(300) {
                return false;
            }
            headless::press("o");
            true
        })),
        ("anchor fold open", Box::new(move |_, _window, _| {
            if !live_row(REAL_FOLD).is_some_and(|r| r.live.expanded) {
                return false;
            }
            let order = anchor_order(&[REAL_PROMPT, REAL_FOLD, &format!("live:{REAL_FAILED}"), REAL_ANSWER_ROW, ANCHOR_NEXT]);
            check(in_order(&order), &format!("open, in order: {order:?}"));
            let titles = titles();
            check(
                titles.starts_with(&[
                    "Worked for 16s · 1 tool".to_owned(),
                    "Thought for 4s: There's a tension here: the task explicitly says not to report to anyone, but th".to_owned(),
                    "Ran sleep 60".to_owned(),
                    "Thought for 2s: Since foreground sleep is blocked, I'll run this in the background instead to sa".to_owned(),
                    "Ran sleep 60".to_owned(),
                ]),
                &format!("O opens the retired turn as its live fold opened: {titles:?}"),
            );
            shot(&out16, "live-15-anchor-retired-open");
            headless::press("o");
            true
        })),
        ("anchor fold closed", Box::new(move |_, _window, _| {
            if live_row(REAL_FOLD).is_none_or(|r| r.live.expanded) {
                return false;
            }
            // A message queued while the turn runs goes below it.
            control("/__control/upsert", &json!({"session": "anchor", "turns": [{"id": ANCHOR_QUEUED, "role": "user", "text": "Also check the docs.", "timestamp": "2026-10-03T11:49:40.000Z", "trace_id": "tr-anchor-3"}]})).is_ok()
        })),
        ("anchor queued", Box::new(move |app, _window, elapsed| {
            if !app.engine.borrow().conversation("anchor").is_some_and(|c| c.index_of(ANCHOR_QUEUED).is_some()) || elapsed < Duration::from_millis(600) {
                return false;
            }
            let order = anchor_order(&[REAL_PROMPT, REAL_ANSWER_ROW, ANCHOR_NEXT, ANCHOR_TOOL, ANCHOR_QUEUED]);
            check(in_order(&order), &format!("the queued message is below the running turn: {order:?}"));
            shot(&out13, "live-12-anchor-queued");
            // The message is steered into the running turn (live_read_rows,
            // Rust Host contract 185): the turn names it in read_rows.
            let started = ANCHOR_STARTED;
            control("/__control/live-event", &json!({"session": "anchor", "event": {"conv": "c-probe", "server_now_ms": started + 12_000, "ops": [
                {"op": "turn", "conv": "c-probe", "turn": {"turn_id": ANCHOR_TURN, "status": "running", "started_at_ms": started, "ended_at_ms": null, "worked_ms": null, "tool_count": 1,
                    "read_rows": [ANCHOR_QUEUED]}},
            ]}}))
            .is_ok()
        })),
        ("anchor steered", Box::new(move |app, _window, elapsed| {
            let read = app.engine.borrow().live_view("anchor").and_then(|v| v.turn()).is_some_and(|t| t.get("read_rows").is_some());
            if !read || elapsed < Duration::from_millis(600) {
                return false;
            }
            // The step began before the message: it stays above it, running
            // or not, as the settled turn will show it (#843).
            let order = anchor_order(&[REAL_PROMPT, REAL_ANSWER_ROW, ANCHOR_NEXT, ANCHOR_TOOL, ANCHOR_QUEUED]);
            check(in_order(&order), &format!("a step begun before the message read into the turn stays above it: {order:?}"));
            shot(&out22, "live-12b-anchor-steered");
            // A step the turn begins after reading it.
            let started = ANCHOR_STARTED;
            control("/__control/live-event", &json!({"session": "anchor", "event": {"conv": "c-probe", "server_now_ms": started + 13_000, "ops": [
                {"op": "upsert", "conv": "c-probe", "id": "x:anchor-2", "kind": "tool", "rev": 1, "item": {"id": "x:anchor-2", "kind": "tool", "rev": 1, "conv": "c-probe", "turn_id": ANCHOR_TURN,
                    "status": "running", "ordinal": 21, "started_at_ms": started + 12_000, "ended_at_ms": null,
                    "tool": {"name": "Bash", "call_id": "anchor-2", "category": "exec", "label": "make docs", "command": "make docs"}}},
            ]}}))
            .is_ok()
        })),
        ("anchor steered after", Box::new(move |app, _window, elapsed| {
            if live_row(ANCHOR_TOOL_AFTER).is_none() || elapsed < Duration::from_millis(600) {
                return false;
            }
            let order = anchor_order(&[REAL_PROMPT, REAL_ANSWER_ROW, ANCHOR_NEXT, ANCHOR_TOOL, ANCHOR_QUEUED, ANCHOR_TOOL_AFTER]);
            check(in_order(&order), &format!("a step begun after the message goes below it: {order:?}"));
            // Grouped: the work before the message folds above it, Working below it.
            app.engine.borrow_mut().set_activity_mode(clarp_core::presentation::GROUPED);
            // Set on the engine directly: apply it now, no Host event will.
            crate::pump();
            true
        })),
        ("anchor steered grouped", Box::new(move |_, _window, elapsed| {
            let before = format!("live:fold:{ANCHOR_TURN}@{ANCHOR_QUEUED}");
            if live_row(&before).is_none() || elapsed < Duration::from_millis(600) {
                if elapsed > Duration::from_secs(12) && elapsed < Duration::from_millis(12_150) {
                    let shown: Vec<String> = rows(&crate::window().expect("window")).iter().map(|r| format!("{}|{}|{}", r.id, r.live.key, r.live.title)).collect();
                    check(false, &format!("no work row before the read message; drawn: {shown:?}"));
                }
                return false;
            }
            let working = format!("live:fold:{ANCHOR_TURN}");
            let order = anchor_order(&[REAL_PROMPT, ANCHOR_NEXT, &before, ANCHOR_QUEUED, &working]);
            check(in_order(&order), &format!("running: the work so far, the message, Working: {order:?}"));
            let title = |key: &str| live_row(key).map(|r| r.live.title.to_string()).unwrap_or_default();
            check(title(&before) == "1 tool" && title(&working) == "Working · 1 tool", &format!("the work so far is counted, Working holds what runs after: {:?} {:?}", title(&before), title(&working)));
            shot(&out23, "live-12c-anchor-steered-grouped");
            // The turn settles: both steps done, the read row still named.
            let started = ANCHOR_STARTED;
            let done = |id: &str, call: &str, label: &str, ordinal: i64, at: i64| json!({"op": "upsert", "conv": "c-probe", "id": id, "kind": "tool", "rev": 2, "item": {"id": id, "kind": "tool", "rev": 2, "conv": "c-probe", "turn_id": ANCHOR_TURN,
                "status": "completed", "ordinal": ordinal, "started_at_ms": at, "ended_at_ms": at + 1_000,
                "tool": {"name": "Bash", "call_id": call, "category": "exec", "label": label, "command": label}}});
            control("/__control/live-event", &json!({"session": "anchor", "event": {"conv": "c-probe", "server_now_ms": started + 15_000, "ops": [
                done("x:anchor-1", "anchor-1", "make test", 20, started + 1_000),
                done("x:anchor-2", "anchor-2", "make docs", 21, started + 12_000),
                {"op": "turn", "conv": "c-probe", "turn": {"turn_id": ANCHOR_TURN, "status": "completed", "started_at_ms": started, "ended_at_ms": started + 14_000, "worked_ms": 14_000, "tool_count": 2,
                    "read_rows": [ANCHOR_QUEUED]}},
            ]}}))
            .is_ok()
        })),
        ("anchor steered settled", Box::new(move |app, _window, elapsed| {
            let working = format!("live:fold:{ANCHOR_TURN}");
            if !live_row(&working).is_some_and(|r| r.live.title.starts_with("Worked")) || elapsed < Duration::from_millis(600) {
                return false;
            }
            let before = format!("live:fold:{ANCHOR_TURN}@{ANCHOR_QUEUED}");
            let order = anchor_order(&[REAL_PROMPT, ANCHOR_NEXT, &before, ANCHOR_QUEUED, &working]);
            check(in_order(&order), &format!("settled, the same order: {order:?}"));
            let title = |key: &str| live_row(key).map(|r| r.live.title.to_string()).unwrap_or_default();
            check(title(&before) == "1 tool" && title(&working) == "Worked for 14s · 1 tool", &format!("the worked time on the last work row: {:?} {:?}", title(&before), title(&working)));
            shot(&out24, "live-12d-anchor-steered-settled");
            app.engine.borrow_mut().set_activity_mode(clarp_core::presentation::ALWAYS_VISIBLE);
            crate::pump();
            // A stale live turn: GET /live kept the first turn running while
            // two newer prompts started turns of their own in /log.
            control("/__control/live-load", &json!({"session": "stale", "fixture": "live-real-stale-turn.json", "agent_id": "agent-stale"})).is_ok()
        })),
        ("stale listed", Box::new(move |app, _window, _| {
            if app.engine.borrow().roster().find("stale").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("stale");
            true
        })),
        ("stale turn", Box::new(move |app, _window, elapsed| {
            let open = app.engine.borrow().selected_session() == "stale" && app.engine.borrow().conversation("stale").is_some_and(|c| c.index_of(STALE_THIRD).is_some());
            if !open || live_row(STALE_LAST).is_none() || elapsed < Duration::from_millis(800) {
                return false;
            }
            let order = anchor_order(&STALE_ORDER);
            check(in_order(&order), &format!("each newer prompt is above the items that started after it: {order:?}"));
            check(status().starts_with("● git push · "), &format!("the status line keeps working: {:?}", status()));
            check(report().follows, "the chat follows");
            let (visible, detail) = last_row_visible();
            check(visible, &format!("a follower stays at the end: {detail}"));
            shot(&out17, "live-16-stale-turn");
            *stale1.borrow_mut() = crate::view::sync_stats();
            // The stale turn goes on: one more item, after the third prompt.
            control("/__control/live-event", &json!({"session": "stale", "event": {"conv": "c-stale", "server_now_ms": STALE_THIRD_MS + 22_000, "ops": [
                {"op": "upsert", "conv": "c-stale", "id": "cl:msg_c4:0", "kind": "message", "rev": 1, "item": {"id": "cl:msg_c4:0", "kind": "message", "rev": 1, "conv": "c-stale",
                    "turn_id": "73894fe2fee39d82", "status": "running", "ordinal": 14, "started_at_ms": STALE_THIRD_MS + 21_000, "ended_at_ms": null, "text": "Pushed.", "phase": "final"}},
            ]}}))
            .is_ok()
        })),
        ("stale goes on", Box::new(move |_, _window, elapsed| {
            if live_row(STALE_NEWEST).is_none() || elapsed < Duration::from_millis(800) {
                return false;
            }
            let mut ids = STALE_ORDER.to_vec();
            ids.push(STALE_NEWEST);
            let order = anchor_order(&ids);
            check(in_order(&order), &format!("the new item goes at the end, nothing else moves: {order:?}"));
            let (_, inserted_before) = *stale2.borrow();
            check(crate::view::sync_stats().1 == inserted_before + 1, &format!("only the new row inserted ({inserted_before} → {})", crate::view::sync_stats().1));
            check(report().follows, "the chat still follows");
            let (visible, detail) = last_row_visible();
            check(visible, &format!("a follower stays at the end: {detail}"));
            true
        })),
    ]
}
