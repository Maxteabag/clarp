use std::path::Path;

use clarp_ports::kv::KeyValueEngine;
use clarp_store_mem::MemKeyValue;
use serde_json::{Map, Value, json};

use crate::{Desk, Error};

fn fields(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn a_team_is_kept_listed_changed_and_deleted_across_a_reopen() {
    let engine = MemKeyValue::new();
    let path = Path::new("desk-test");
    let at = 1_795_000_000_000;
    let desk = Desk::open(engine.open(path).unwrap()).unwrap();
    let before = desk.version();
    let made = desk
        .create("t1".into(), &fields(json!({"name": "Runtime"})), at)
        .unwrap();
    assert_eq!(made["name"], "Runtime");
    assert!(desk.version() > before);
    desk.add("t1", "a1".into(), at).unwrap();
    let listed = desk.list();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["member_agent_ids"], json!(["a1"]));
    assert!(matches!(
        desk.add("none", "a1".into(), at),
        Err(Error::Missing(_))
    ));
    drop(desk);

    let desk = Desk::open(engine.open(path).unwrap()).unwrap();
    assert_eq!(desk.list().len(), 1);
    let nudged = desk.nudge("t1", false, at + 1).unwrap();
    assert_eq!(nudged["nudge_enabled"], false);
    desk.remove("t1", "a1").unwrap();
    assert_eq!(desk.list()[0]["member_agent_ids"], json!([]));
    desk.delete("t1").unwrap();
    assert!(desk.list().is_empty());
    assert!(matches!(desk.delete("t1"), Err(Error::Missing(_))));
}

#[test]
fn a_disabled_desk_reads_empty_and_refuses_every_write() {
    let desk = Desk::disabled();
    assert!(desk.list().is_empty());
    assert_eq!(desk.version(), 0);
    assert_eq!(desk.latest_promotion(), 0);
    desk.maintain().unwrap();
    let refused = desk.create("t1".into(), &fields(json!({"name": "x"})), 1);
    assert!(matches!(refused, Err(Error::Storage(_))));
    assert_eq!(
        desk.memory("a1", &["search".into(), "--question".into(), "q".into()], 1),
        Err((1, crate::leader_memory::DENIED.to_string()))
    );
}
