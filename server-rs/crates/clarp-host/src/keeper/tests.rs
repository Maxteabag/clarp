use clarp_goals_domain::keeper::{RECEIPTS_MAX_AGE_MS, RECEIPTS_MAX_TOTAL};
use super::run_loop::next_sleep;
use super::world::keeper_event;
use super::*;

#[test]
fn the_keeper_uses_the_recorded_owner_local_event_id() {
    let record=serde_json::from_value(json!({"event_id":75,"plan_id":"a:p","at":20,"kind":"updater","subject":"goal","actor_kind":"system","actor_agent_id":"k","delegation_id":"goal-keeper","basis":"","source_refs":[],"reason":"","prior":null,"new":{},"plan_revision":7})).unwrap();
    let e = keeper_event(record);
    assert_eq!(
        (e.event_id, e.at, e.kind.as_str(), e.delegation_id.as_str()),
        (75, 20, "updater", ROLE)
    );
}

#[test]
fn prune_receipts_enforces_age_and_global_rolling_cap() {
    let now = 100 * 86_400_000;
    let mut receipts: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    // 10 expired receipts (> 7 days old)
    for i in 0..10 {
        receipts
            .entry("old-plan".to_string())
            .or_default()
            .push(json!({
                "receipt_id": format!("expired-{i}"),
                "plan_id": "old-plan",
                "created_at": now - RECEIPTS_MAX_AGE_MS - 1_000 - i,
            }));
    }
    // 600 recent receipts spread across 6 goals (100 each)
    for g in 0..6 {
        let plan = format!("plan-{g}");
        for i in 0..100 {
            let ts = now - 60_000 + (g * 100 + i);
            receipts.entry(plan.clone()).or_default().push(json!({
                "receipt_id": format!("r-{g}-{i:03}"),
                "plan_id": plan,
                "created_at": ts,
            }));
        }
    }
    let pruned = prune_receipts(&mut receipts, now);
    // 10 expired + 100 oldest of the 600 recent = 110 pruned, leaving exactly 500.
    assert_eq!(pruned.len(), 110);
    let remaining: usize = receipts.values().map(Vec::len).sum();
    assert_eq!(remaining, RECEIPTS_MAX_TOTAL);
    assert!(!receipts.contains_key("old-plan"));
    assert!(!receipts.contains_key("plan-0"));
}

#[test]
fn keeper_sleep_idles_when_no_open_goals_and_preserves_fast_tests() {
    let every = Duration::from_secs(15);
    assert_eq!(next_sleep(false, every, IDLE_CAP), IDLE_CAP);
    assert_eq!(next_sleep(true, every, IDLE_CAP), every);
    let fast = Duration::from_millis(100);
    assert_eq!(next_sleep(false, fast, IDLE_CAP), fast);
}
