//! Regression tests for user message ordering while an agent is working:
//! two follow-up messages steered into an active turn must keep their exact
//! send / Host order across `adopt_tail_order`, `merge_rows`, `replace_rows`,
//! `insertion_row`, client-vs-Host clock skew, and `live_present` splicing.

use std::collections::HashSet;

use clarp_core::conversation::{Conversation, LoadKind, Op, replay};
use clarp_core::live::LiveView;
use clarp_core::live_present::{Options, Presented, present};
use clarp_core::protocol::Message;
use serde_json::{Value, json};

const TURN_ID: &str = "turn-active-16";
const PROMPT_ID: &str = "u-prompt-001";
const TOOL_ID: &str = "c-prompt-001-call-1";
const FIRST_CLIENT: &str = "steer-first-001";
const FIRST_ID: &str = "u-steer-first-001";
const SECOND_CLIENT: &str = "steer-second-002";
const SECOND_ID: &str = "u-steer-second-002";

// Host revision spacing (matching the Host's log sequence shift).
const REV_PROMPT: i64 = 261_095_424;
const REV_TOOL: i64 = 278_921_216;
const REV_FIRST: i64 = 288_358_400;
const REV_SECOND: i64 = 292_552_704;

struct Harness {
    model: Conversation,
    mirror: Vec<Message>,
}

impl Harness {
    fn new(session: &str) -> Self {
        let mut h = Self { model: Conversation::new(), mirror: Vec::new() };
        h.model.open_session(session);
        h.sync();
        h
    }

    fn sync(&mut self) {
        let ops: Vec<Op> = self.model.take_ops();
        replay(&mut self.mirror, &ops);
        assert_eq!(self.mirror, self.model.rows(), "mirror diverged after {ops:?}");
        for (row, message) in self.model.rows().iter().enumerate() {
            assert_eq!(self.model.index_of(&message.id), Some(row), "index mismatch for {}", message.id);
        }
    }

    fn log(&mut self, response: Value, kind: LoadKind) {
        self.model.apply_log(response.as_object().expect("object"), kind);
        self.sync();
    }

    fn optimistic(&mut self, id: &str, text: &str) {
        self.model.add_optimistic(id, text);
        self.sync();
    }

    fn confirm(&mut self, id: &str) {
        self.model.confirm_delivery(id);
        self.sync();
    }

    fn ids(&self) -> Vec<&str> {
        self.model.rows().iter().map(|m| m.id.as_str()).collect()
    }
}

fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn prompt_turn(base_ms: i64) -> Value {
    json!({
        "id": PROMPT_ID,
        "role": "user",
        "text": "Walk through the example step by step.",
        "timestamp": stamp(base_ms),
        "trace_id": TURN_ID,
        "revision": REV_PROMPT
    })
}

fn tool_turn(base_ms: i64) -> Value {
    json!({
        "id": TOOL_ID,
        "role": "assistant",
        "kind": "tool",
        "text": "",
        "timestamp": stamp(base_ms + 7_722),
        "trace_id": TURN_ID,
        "revision": REV_TOOL,
        "tools": [{"id": "call-1", "name": "Read", "summary": "Inspect module", "status": "ok"}]
    })
}

fn steered_turn(id: &str, client_id: &str, text: &str, at_ms: i64, rev: i64) -> Value {
    json!({
        "id": id,
        "role": "user",
        "text": text,
        "timestamp": stamp(at_ms),
        "revision": rev,
        "delivery": {"state": "handed_over", "rev": 2, "for": {"client_msg_id": client_id}},
        "read_into": {"trace_id": TURN_ID, "turn": 16, "at": "steer"}
    })
}

fn page(turns: Vec<Value>, latest: i64) -> Value {
    json!({"conversation_id": "conv-active", "latest_revision": latest, "has_more": false, "turns": turns})
}

/// Exact live repro under clock skew (desktop clock behind Host clock):
/// first steered message is already in `/log`, second is confirmed 2xx
/// (`sent_here == true, pending == false, revision == 0`) with a local-clock
/// timestamp earlier than the first message's Host timestamp, and a
/// `delivery-updated` tail read arrives before the second message is in `/log`.
#[test]
fn delivery_updated_tail_with_client_clock_behind_host_keeps_steered_order() {
    let mut h = Harness::new("tutor");
    // Host clock is 60 seconds ahead of local desktop clock.
    let host_base = chrono::Utc::now().timestamp_millis() + 60_000;
    h.log(page(vec![prompt_turn(host_base), tool_turn(host_base)], REV_TOOL), LoadKind::Tail);

    // First follow-up sent and filed by Host.
    h.optimistic(FIRST_CLIENT, "Maybe look at the code to understand it");
    h.confirm(FIRST_CLIENT);
    let first_row = steered_turn(FIRST_ID, FIRST_CLIENT, "Maybe look at the code to understand it", host_base + 16_316, REV_FIRST);
    h.log(page(vec![first_row.clone()], REV_FIRST), LoadKind::Delta);

    // Second follow-up sent 4s later, confirmed 2xx, not yet returned by /log.
    // Its optimistic timestamp is local Utc::now() (< host_base + 16_316).
    h.optimistic(SECOND_CLIENT, "I think it is in repo/service");
    h.confirm(SECOND_CLIENT);

    // `delivery-updated` triggers a tail read before the second row is in /log.
    h.log(page(vec![prompt_turn(host_base), tool_turn(host_base), first_row], REV_FIRST), LoadKind::Tail);
    assert_eq!(h.ids(), [PROMPT_ID, TOOL_ID, FIRST_ID, SECOND_ID], "confirmed local send must stay after earlier Host row");

    // Second follow-up arrives in /log delta with its higher Host revision.
    let second_row = steered_turn(SECOND_ID, SECOND_CLIENT, "I think it is in repo/service", host_base + 20_383, REV_SECOND);
    h.log(page(vec![second_row], REV_SECOND), LoadKind::Delta);
    assert_eq!(h.ids(), [PROMPT_ID, TOOL_ID, FIRST_ID, SECOND_ID], "steered messages keep exact send order");
}

/// Zero clock skew: first follow-up is still `pending == true` (waiting for its
/// `/send` 2xx) while the second is already confirmed (`sent_here == true,
/// pending == false`), and `delivery-updated` triggers `LoadKind::Tail`.
#[test]
fn delivery_updated_tail_keeps_order_when_first_send_is_still_pending() {
    for first_in_tail in [false, true] {
        let mut h = Harness::new("tutor");
        let base = chrono::Utc::now().timestamp_millis() - 30_000;
        h.log(page(vec![prompt_turn(base), tool_turn(base)], REV_TOOL), LoadKind::Tail);

        h.optimistic(FIRST_CLIENT, "First steered message");
        h.optimistic(SECOND_CLIENT, "Second steered message");
        // Second confirms before first.
        h.confirm(SECOND_CLIENT);

        let mut tail_turns = vec![prompt_turn(base), tool_turn(base)];
        if first_in_tail {
            tail_turns.push(steered_turn(FIRST_ID, FIRST_CLIENT, "First steered message", base + 16_316, REV_FIRST));
        }
        h.log(page(tail_turns, if first_in_tail { REV_FIRST } else { REV_TOOL }), LoadKind::Tail);
        assert_eq!(
            h.ids(),
            [PROMPT_ID, TOOL_ID, FIRST_ID, SECOND_ID],
            "second confirmed send must never jump above first pending send (first_in_tail={first_in_tail})"
        );
    }
}

/// If a later message arrives in `/log` delta while an earlier optimistic send
/// is still `pending == true, revision == 0` (so `insertion_row` temporarily
/// placed the later message above the pending row), receiving the earlier
/// send's first Host revision immediately restores Host order without waiting
/// for a tail reload.
#[test]
fn first_host_revision_reconciles_order_after_pending_insertion_inversion() {
    let mut h = Harness::new("tutor");
    let base = 1_795_600_000_000i64;
    h.log(page(vec![prompt_turn(base), tool_turn(base)], REV_TOOL), LoadKind::Tail);

    // First send is pending with revision 0.
    h.optimistic(FIRST_CLIENT, "First follow-up");
    // Second send arrives from /log (e.g. another client or earlier delta) first.
    let second_row = steered_turn(SECOND_ID, SECOND_CLIENT, "Second follow-up", base + 20_383, REV_SECOND);
    h.log(page(vec![second_row], REV_SECOND), LoadKind::Delta);
    // Now first send arrives from /log with its lower Host revision.
    let first_row = steered_turn(FIRST_ID, FIRST_CLIENT, "First follow-up", base + 16_316, REV_FIRST);
    h.log(page(vec![first_row], REV_FIRST), LoadKind::Delta);

    assert_eq!(h.ids(), [PROMPT_ID, TOOL_ID, FIRST_ID, SECOND_ID], "first Host revision moves row into Host order");
}

/// If a replacement read carries the second message before the first local
/// optimistic send has appeared in `/log`, receiving the first message's delta
/// immediately moves it back above the second message.
#[test]
fn replace_then_delta_reconciles_steered_message_order() {
    let mut h = Harness::new("tutor");
    let base = 1_795_600_000_000i64;
    h.log(page(vec![prompt_turn(base), tool_turn(base)], REV_TOOL), LoadKind::Tail);

    h.optimistic(FIRST_CLIENT, "First follow-up");
    h.confirm(FIRST_CLIENT);
    h.optimistic(SECOND_CLIENT, "Second follow-up");
    h.confirm(SECOND_CLIENT);

    let second_row = steered_turn(SECOND_ID, SECOND_CLIENT, "Second follow-up", base + 20_383, REV_SECOND);
    h.log(page(vec![prompt_turn(base), tool_turn(base), second_row], REV_SECOND), LoadKind::Replace);

    let first_row = steered_turn(FIRST_ID, FIRST_CLIENT, "First follow-up", base + 16_316, REV_FIRST);
    h.log(page(vec![first_row], REV_FIRST), LoadKind::Delta);
    assert_eq!(h.ids(), [PROMPT_ID, TOOL_ID, FIRST_ID, SECOND_ID]);
}

/// An assistant acknowledgment whose revision rises later must NOT pull a
/// newer user message above it when the user message gets its first Host revision.
#[test]
fn higher_revision_earlier_assistant_row_does_not_pull_newer_user_send_above_it() {
    let mut h = Harness::new("tutor");
    let base = 1_795_600_000_000i64;
    h.log(
        page(
            vec![
                prompt_turn(base),
                json!({
                    "id": "r-ack",
                    "role": "assistant",
                    "kind": "commentary",
                    "phase": "commentary",
                    "text": "On it.",
                    "timestamp": stamp(base + 2_000),
                    "revision": REV_SECOND + 10
                }),
            ],
            REV_SECOND + 10,
        ),
        LoadKind::Tail,
    );
    h.optimistic(FIRST_CLIENT, "Follow-up after ack");
    h.confirm(FIRST_CLIENT);
    let first_row = steered_turn(FIRST_ID, FIRST_CLIENT, "Follow-up after ack", base + 16_316, REV_FIRST);
    h.log(page(vec![first_row], REV_SECOND + 10), LoadKind::Delta);
    assert_eq!(h.ids(), [PROMPT_ID, "r-ack", FIRST_ID]);
}

fn live_splice_order(presented: &Presented, rows: &[Message]) -> Vec<String> {
    let taken: HashSet<&str> = presented.entries.iter().map(|e| e.row.as_str()).filter(|r| !r.is_empty()).collect();
    let rest: Vec<&Message> = rows
        .iter()
        .filter(|r| !taken.contains(r.id.as_str()) && !presented.absorbed_rows.contains(&r.id) && !presented.hidden_rows.contains(&r.id))
        .collect();
    let sent = rest.iter().rposition(|r| !(r.pending || r.delivery_failed)).map_or(0, |i| i + 1);
    let anchors: Vec<usize> = presented.anchors(&rest).into_iter().map(|at| at.min(sent)).collect();
    let mut order: Vec<String> = rest.iter().map(|r| r.id.clone()).collect();
    for (entry, at) in presented.entries.iter().zip(anchors).rev() {
        let label = if entry.row.is_empty() { entry.key.clone() } else { entry.row.clone() };
        order.insert(at.min(order.len()), label);
    }
    order
}

/// Full two-steered-messages live rendering scenario (Grouped mode):
/// prompt, `1 tool`, first steered message, second steered message, then
/// `Working` — including while the second message is still `sent_here` with
/// desktop clock skewed 30s behind the Host.
#[test]
fn two_steered_messages_while_working_render_in_order_under_clock_skew() {
    let mut h = Harness::new("tutor");
    // Host clock is 30s ahead of desktop clock.
    let host_base = chrono::Utc::now().timestamp_millis() + 30_000;
    h.log(page(vec![prompt_turn(host_base), tool_turn(host_base)], REV_TOOL), LoadKind::Tail);

    // First steered message filed and read into the running turn.
    h.optimistic(FIRST_CLIENT, "Look at the code first");
    h.confirm(FIRST_CLIENT);
    let first_row = steered_turn(FIRST_ID, FIRST_CLIENT, "Look at the code first", host_base + 16_316, REV_FIRST);
    h.log(page(vec![first_row.clone()], REV_FIRST), LoadKind::Delta);

    // Second steered message confirmed locally, not yet in /log (local clock 30s behind Host).
    h.optimistic(SECOND_CLIENT, "Check the service folder");
    h.confirm(SECOND_CLIENT);

    // Live turn has completed 1 tool and read the first steered message so far.
    let tool_item = json!({
        "id": "live-call-1",
        "kind": "tool",
        "rev": 1,
        "conv": "conv-active",
        "turn_id": TURN_ID,
        "status": "completed",
        "ordinal": 1,
        "started_at_ms": host_base + 7_722,
        "ended_at_ms": host_base + 8_000,
        "tool": {"name": "Read", "call_id": "call-1", "category": "read", "group": null, "label": "Inspect module"}
    });
    let mut view = LiveView::new();
    let snap1 = json!({
        "conv": "conv-active",
        "session": "tutor",
        "agent_id": "a1",
        "epoch": "e1",
        "lseq": 1,
        "server_now_ms": host_base + 18_000,
        "activity": {"state": "thinking", "turn_id": TURN_ID},
        "turn": {
            "turn_id": TURN_ID,
            "status": "running",
            "started_at_ms": host_base,
            "tool_count": 1,
            "read_rows": [FIRST_ID],
            "read_rows_at": ["steer"]
        },
        "items": [tool_item.clone()]
    });
    view.apply_snapshot(snap1.as_object().unwrap());

    let opts = Options { fold_running: true, host_now_ms: host_base + 18_000, ..Options::default() };
    let before_second_read = present(&view, h.model.rows(), &opts);
    assert_eq!(
        live_splice_order(&before_second_read, h.model.rows()),
        [PROMPT_ID, &format!("live:fold:{TURN_ID}@{FIRST_ID}"), FIRST_ID, &format!("live:fold:{TURN_ID}"), SECOND_ID],
        "clock skew on unread sent_here row must not push 1 tool or Working past it"
    );

    // Second steered message lands in /log and is read into the turn.
    let second_row = steered_turn(SECOND_ID, SECOND_CLIENT, "Check the service folder", host_base + 20_383, REV_SECOND);
    h.log(page(vec![second_row], REV_SECOND), LoadKind::Delta);
    let snap2 = json!({
        "conv": "conv-active",
        "session": "tutor",
        "agent_id": "a1",
        "epoch": "e1",
        "lseq": 2,
        "server_now_ms": host_base + 22_000,
        "activity": {"state": "thinking", "turn_id": TURN_ID},
        "turn": {
            "turn_id": TURN_ID,
            "status": "running",
            "started_at_ms": host_base,
            "tool_count": 1,
            "read_rows": [FIRST_ID, SECOND_ID],
            "read_rows_at": ["steer", "steer"]
        },
        "items": [tool_item]
    });
    view.apply_snapshot(snap2.as_object().unwrap());

    let after_both_read = present(&view, h.model.rows(), &opts);
    assert_eq!(
        live_splice_order(&after_both_read, h.model.rows()),
        [PROMPT_ID, &format!("live:fold:{TURN_ID}@{FIRST_ID}"), FIRST_ID, SECOND_ID, &format!("live:fold:{TURN_ID}")],
        "screen order: prompt, 1 tool, first steered message, second steered message, Working"
    );
}
