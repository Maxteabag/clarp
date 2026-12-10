use std::path::Path;
use std::sync::{Arc, Mutex};

use clarp_ports::clock::SystemClock;
use clarp_ports::kv::{KeyValue, KeyValueEngine};
use clarp_store_mem::MemKeyValue;
use serde::Deserialize;

use super::{LeftOut, Name, Watched, rows, walk};
use crate::unkept::Log;

#[derive(Debug, Deserialize, serde::Serialize, PartialEq)]
struct Row {
    count: u64,
}

fn log() -> (Log, Arc<Mutex<Vec<String>>>) {
    let said: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard = said.clone();
    let log = Log::to(
        move |line| heard.lock().unwrap().push(line.to_string()),
        Arc::new(SystemClock),
    );
    (log, said)
}

fn store() -> Box<dyn KeyValue> {
    MemKeyValue::new().open(Path::new("/kept-tests")).unwrap()
}

#[test]
fn each_row_is_read_alone_and_one_that_cannot_be_is_left_out_counted_and_named() {
    let (log, said) = log();
    let left = LeftOut::default();
    let mut store = store();
    store.put("peer", "a", br#"{"count":1}"#).unwrap();
    store.put("peer", "b", b"no json").unwrap();
    store
        .put("peer", "c", br#"{"session":"s-1","persona":"P"}"#)
        .unwrap();
    store.put("peer", "d", br#"{"count":4}"#).unwrap();
    let read = rows::<Row>(store.as_mut(), "peer", &left, &log).unwrap();
    let keys: Vec<&str> = read.read.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["a", "d"]);
    assert_eq!(read.read[1].1, Row { count: 4 });
    // What names an agent keeps its names.
    let held = Name {
        session: "s-1".to_string(),
        persona: "P".to_string(),
        ..Name::default()
    };
    assert_eq!(read.names, [held]);
    assert_eq!(left.counts().get("peer"), Some(&2));
    // Said once each, by kind and key, and never what is in it; read again, said no more.
    let lines = said.lock().unwrap().clone();
    assert_eq!(
        lines,
        [
            "clarp-host: a record of the kind peer could not be read and is left out: b",
            "clarp-host: a record of the kind peer could not be read and is left out: c",
        ]
    );
    rows::<Row>(store.as_mut(), "peer", &left, &log).unwrap();
    assert_eq!(said.lock().unwrap().len(), 2);
    assert_eq!(
        left.line(),
        "clarp-host: 2 records read at the start could not be read and are left out (peer 2)"
    );
}

#[test]
fn a_delete_of_a_key_left_out_is_said_as_a_delete_and_a_retire_in_its_own_words() {
    let (log, said) = log();
    let left = Arc::new(LeftOut::default());
    let mut inner = store();
    inner.put("peer", "b", b"no json").unwrap();
    rows::<Row>(inner.as_mut(), "peer", &left, &log).unwrap();
    let mut store = Watched::new(inner, left.clone(), log.clone());
    store.delete("peer", "b").unwrap();
    assert!(left.counts().is_empty());
    left.retire_later("agent-ledger", "gone-1", &log);
    left.not_run("opencode");
    left.not_run("opencode");
    assert_eq!(left.not_run_counts().get("opencode"), Some(&2));
    let lines = said.lock().unwrap().clone();
    assert!(
        lines
            .iter()
            .any(|s| s.ends_with("could not be read was deleted: b")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|s| s
            .ends_with("could not be retired now and are retired at a later start: gone-1")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|s| s.contains("written anew")),
        "{lines:?}"
    );
}

#[derive(Debug, Default, serde::Deserialize, serde::Serialize, PartialEq)]
#[serde(default)]
struct Book {
    rows: Vec<Row>,
    by_name: std::collections::BTreeMap<String, Row>,
    note: String,
}

#[test]
fn a_books_entries_that_do_not_fit_are_carried_through_and_put_back_as_they_came() {
    use super::{carry, fits_carried, saved, unfit};
    use serde_json::json;
    // A document that is an object: one item of a list and one entry of a map do not fit.
    let stored = json!({
        "rows": [{"count": 1}, {"count": "many"}, {"count": 3}],
        "by_name": {"a": {"count": 1}, "b": {"nothing": true}},
        "note": "kept",
    });
    let bytes = serde_json::to_vec(&stored).unwrap();
    assert!(!super::fits::<Book>(&bytes));
    assert!(fits_carried::<Book, serde_json::Value>(
        &bytes,
        &["rows", "by_name"]
    ));
    assert_eq!(
        unfit::<Book, serde_json::Value>(&bytes, &["rows", "by_name"]),
        ["rows[0]", "by_name.b"]
    );
    let mut document = stored.clone();
    let carried = carry::<Book, serde_json::Value>(&mut document, &["rows", "by_name"]);
    let book: Book = serde_json::from_value(document).unwrap();
    assert_eq!(book.rows, [Row { count: 1 }, Row { count: 3 }]);
    assert_eq!(book.note, "kept");
    // Saved, what was carried is there again as it came.
    let back: serde_json::Value = serde_json::from_slice(&saved(&book, &carried)).unwrap();
    assert!(
        back["rows"]
            .as_array()
            .unwrap()
            .contains(&json!({"count": "many"}))
    );
    assert_eq!(back["by_name"]["b"], json!({"nothing": true}));
    assert_eq!(back["by_name"]["a"], json!({"count": 1}));
    // A document that is one list.
    let list = serde_json::to_vec(&json!([{"count": 1}, "no row", {"count": 2}])).unwrap();
    assert_eq!(unfit::<Vec<Row>, Row>(&list, &[]), ["[0]"]);
    let mut document: serde_json::Value = serde_json::from_slice(&list).unwrap();
    let carried = carry::<Vec<Row>, Row>(&mut document, &[]);
    let rows: Vec<Row> = serde_json::from_value(document).unwrap();
    assert_eq!(rows.len(), 2);
    let back: serde_json::Value = serde_json::from_slice(&saved(&rows, &carried)).unwrap();
    assert_eq!(back.as_array().unwrap().len(), 3);
}

#[test]
fn an_entry_its_desk_writes_anew_is_carried_no_more() {
    use super::carry;
    use serde_json::json;
    let mut document = json!({"rows": [], "by_name": {"b": {"nothing": true}}, "note": ""});
    let mut carried = carry::<Book, serde_json::Value>(&mut document, &["rows", "by_name"]);
    let mut book: Book = serde_json::from_value(document).unwrap();
    // Another key written: the entry carried stays.
    book.by_name.insert("a".into(), Row { count: 1 });
    let other = carried.written_over(&serde_json::to_value(&book).unwrap());
    assert!(other.is_empty());
    // Its own key written by the desk: that write is its repair.
    book.by_name.insert("b".into(), Row { count: 2 });
    let over = carried.written_over(&serde_json::to_value(&book).unwrap());
    assert_eq!(over, [("by_name".to_string(), "b".to_string())]);
    carried.forget("by_name", "b");
    assert!(carried.labels().is_empty());
}

#[test]
fn a_desks_own_key_that_ends_like_a_copy_is_its_record() {
    let (log, _) = log();
    let left = Arc::new(LeftOut::default());
    let mut inner = store();
    // A peer named so, never set aside: read as the peer it is.
    inner
        .put("peer", "p.unreadable", br#"{"count":1}"#)
        .unwrap();
    let read = rows::<Row>(inner.as_mut(), "peer", &left, &log).unwrap();
    assert_eq!(read.read.len(), 1);
    // A place under such a key is no copy: the delete of its neighbour does not take it.
    inner.put("kept.place", "s", b"{}").unwrap();
    inner.put("kept.place", "s.unreadable", b"{}").unwrap();
    let mut store = Watched::new(inner, left, log);
    store.delete("kept.place", "s").unwrap();
    assert!(store.get("kept.place", "s.unreadable").unwrap().is_some());
}

#[test]
fn nothing_left_out_counts_nothing() {
    let left = LeftOut::default();
    assert!(left.counts().is_empty());
    assert_eq!(
        left.line(),
        "clarp-host: every record read at the start could be read"
    );
}

#[test]
fn no_sign_of_a_secret_key_reaches_the_log() {
    let (log, said) = log();
    let left = Arc::new(LeftOut::default());
    let secret = "0123456789abcdefghijklmnopqrstuv";
    let other = "zyxwvutsrqponmlkjihgfedcba987654";
    // A push token (declared secret), and a key of a kind nobody declared.
    left.left_out("push", secret, &log);
    left.left_out("push", other, &log);
    left.left_out("kept.nobody-declared-this", secret, &log);
    left.set_aside("kept.opening_by_token", secret, &log);
    let mut inner = store();
    inner.put("push", secret, b"[]").unwrap();
    let mut store = Watched::new(inner, left.clone(), log.clone());
    store.put("push", secret, b"{}").unwrap();
    store.delete("push", other).unwrap();
    let lines = said.lock().unwrap().clone();
    assert_eq!(
        lines[..2],
        [
            "clarp-host: a record of the kind push could not be read and is left out: 1 of this kind so far",
            "clarp-host: a record of the kind push could not be read and is left out: 2 of this kind so far",
        ]
    );
    assert_eq!(lines.len(), 6, "{lines:?}");
    // Not one sign of either key, not even the first.
    for line in &lines {
        for key in [secret, other] {
            assert!(!line.contains(&key[..2]), "{line}");
        }
    }
    // A plain key is printed whole.
    left.left_out("peer", "far-away", &log);
    assert!(
        said.lock()
            .unwrap()
            .last()
            .unwrap()
            .ends_with("left out: far-away")
    );
}

#[test]
fn the_walk_counts_every_kind_and_a_books_own_write_repairs_nothing() {
    let (log, _) = log();
    let left = Arc::new(LeftOut::default());
    let mut inner = store();
    inner.put("agent", "agent-a", b"no json").unwrap();
    inner.put("kept.schedule", "all", b"{ not a list").unwrap();
    // The walk alone, no desk reading after it: the row is left out, the book moved aside.
    walk(inner.as_mut(), &left, &log).unwrap();
    assert!(left.is_left_out("agent", "agent-a"));
    assert!(left.is_left_out("kept.schedule", "all.unreadable"));
    // A row of a book its desk left out (a janitors' row not of its table) is written by the
    // Host itself: that repairs nothing, and it is still counted.
    left.left_out("kept.janitor-run", "r-1", &log);
    let mut store = Watched::new(inner, left.clone(), log);
    store.put("kept.janitor-run", "r-1", b"{}").unwrap();
    let writes = vec![(
        "kept.janitor-run".to_string(),
        "r-1".to_string(),
        Some(b"{}".to_vec()),
    )];
    store.put_together(&writes).unwrap();
    assert!(left.is_left_out("kept.janitor-run", "r-1"));
    assert_eq!(left.counts().get("janitor-run"), Some(&1));
}

#[test]
fn a_books_record_is_moved_aside_never_over_a_copy_and_goes_with_its_key() {
    let (log, said) = log();
    let left = Arc::new(LeftOut::default());
    let mut inner = store();
    inner.put("kept.schedule", "all", b"first").unwrap();
    walk(inner.as_mut(), &left, &log).unwrap();
    // Moved: the key is free, the copy stands, and it is in the register.
    assert_eq!(inner.get("kept.schedule", "all").unwrap(), None);
    assert_eq!(
        inner
            .get("kept.schedule", "all.unreadable")
            .unwrap()
            .as_deref(),
        Some(&b"first"[..])
    );
    // A second under the same key takes the next free name: the first copy is not written over.
    inner.put("kept.schedule", "all", b"second").unwrap();
    walk(inner.as_mut(), &left, &log).unwrap();
    assert_eq!(
        inner
            .get("kept.schedule", "all.unreadable")
            .unwrap()
            .as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(
        inner
            .get("kept.schedule", "all.unreadable.2")
            .unwrap()
            .as_deref(),
        Some(&b"second"[..])
    );
    // At a later start the copies are counted again, as long as they stand.
    let later = Arc::new(LeftOut::default());
    walk(inner.as_mut(), &later, &log).unwrap();
    assert_eq!(later.counts().get("schedule"), Some(&2));
    // A delete of the key takes its copies along, in one delete said once.
    let mut store = Watched::new(inner, later.clone(), log);
    store.put("kept.schedule", "all", b"[]").unwrap();
    store.delete("kept.schedule", "all").unwrap();
    assert_eq!(store.get("kept.schedule", "all.unreadable").unwrap(), None);
    assert_eq!(
        store.get("kept.schedule", "all.unreadable.2").unwrap(),
        None
    );
    assert!(store.list("kept.set-aside").unwrap().is_empty());
    assert!(later.counts().is_empty());
    let lines = said.lock().unwrap().clone();
    let deleted = lines
        .iter()
        .filter(|line| line.contains("was deleted with the 2 set aside beside it: all"))
        .count();
    assert_eq!(deleted, 1);
}

#[test]
fn the_owners_write_repairs_a_record_and_the_rest_stays_as_it_came() {
    let (log, said) = log();
    let left = Arc::new(LeftOut::default());
    let mut inner = store();
    inner.put("peer", "b", b"no json").unwrap();
    inner.put("peer", "c", b"nor this").unwrap();
    rows::<Row>(inner.as_mut(), "peer", &left, &log).unwrap();
    let mut store = Watched::new(inner, left.clone(), log);
    // Another key written: what was left out is untouched, and still counted.
    store.put("peer", "a", br#"{"count":1}"#).unwrap();
    assert_eq!(
        store.get("peer", "c").unwrap().as_deref(),
        Some(&b"nor this"[..])
    );
    assert_eq!(left.counts().get("peer"), Some(&2));
    // The owner writes one anew: said, and no longer counted.
    store.put("peer", "b", br#"{"count":2}"#).unwrap();
    assert_eq!(left.counts().get("peer"), Some(&1));
    assert!(!left.is_left_out("peer", "b") && left.is_left_out("peer", "c"));
    let writes = vec![("peer".to_string(), "c".to_string(), Some(b"{}".to_vec()))];
    store.put_together(&writes).unwrap();
    assert!(left.counts().is_empty());
    let lines = said.lock().unwrap().clone();
    assert!(
        lines
            .iter()
            .any(|s| s.ends_with("could not be read was written anew: b"))
    );
    assert!(
        lines
            .iter()
            .any(|s| s.ends_with("could not be read was written anew: c"))
    );
}
