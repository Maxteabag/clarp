//! The SQLite engine passes the suite every log engine must pass, and keeps its own promises.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use clarp_codec::standard_set;
use clarp_ports::log::{Kinds, LogEngine, NewItem};
use clarp_ports::testkit::{
    key_value_conformance, log_engine_conformance, read_committed_conformance, scratch_dir,
};
use clarp_store_sqlite::{LOG_FILE, SqliteEngine, SqliteKeyValue};

#[test]
fn sqlite_passes_the_log_engine_suite() {
    let root = scratch_dir("sqlite-suite");
    let none = standard_set("none").unwrap();
    let zstd = standard_set("zstd").unwrap();
    log_engine_conformance(
        &SqliteEngine::new(),
        &root.join("agents/a"),
        &root.join("agents/b"),
        &none,
        &zstd,
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn sqlite_reads_what_was_committed_beside_its_writer() {
    let root = scratch_dir("sqlite-committed");
    read_committed_conformance(
        &SqliteEngine::new(),
        &root.join("agents/a"),
        &root.join("agents/never"),
        &standard_set("zstd").unwrap(),
    );
    assert!(
        !root.join("agents/never").exists(),
        "a reader makes no directory and no file"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn sqlite_passes_the_suite_starting_compressed() {
    let root = scratch_dir("sqlite-suite-zstd");
    let none = standard_set("none").unwrap();
    let zstd = standard_set("zstd").unwrap();
    log_engine_conformance(
        &SqliteEngine::new(),
        &root.join("agents/a"),
        &root.join("agents/b"),
        &zstd,
        &none,
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_agent_is_one_directory_with_one_log_file() {
    let root = scratch_dir("sqlite-dir");
    let dir = root.join("agents/maximus");
    let mut log = SqliteEngine::new()
        .open(&dir, standard_set("zstd").unwrap())
        .unwrap();
    log.append(&[NewItem {
        turn: None,
        kind: 1,
        ts_ms: 1,
        key: None,
        body: b"hello".to_vec(),
    }])
    .unwrap();
    drop(log);
    assert!(
        dir.join(LOG_FILE).is_file(),
        "the log is {LOG_FILE} inside the agent's directory"
    );

    // Moving the directory moves the agent's history.
    let moved = root.join("elsewhere/maximus");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(&dir, &moved).unwrap();
    let log = SqliteEngine::new()
        .open(&moved, standard_set("zstd").unwrap())
        .unwrap();
    assert_eq!(log.read_tail(Kinds::ALL, 1).unwrap()[0].body, b"hello");
    drop(log);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_failed_append_leaves_the_log_as_it_was() {
    use clarp_ports::codec::{CodecError, CodecSet, CodecTag, Compressor};
    use std::sync::Arc;

    /// Refuses any body that contains a zero byte, to fail in the middle of a batch.
    struct Picky;
    impl Compressor for Picky {
        fn name(&self) -> &str {
            "picky"
        }
        fn compress(&self, plain: &[u8]) -> Result<Vec<u8>, CodecError> {
            if plain.contains(&0) {
                Err(CodecError::Encode("a zero byte".to_string()))
            } else {
                Ok(plain.to_vec())
            }
        }
        fn decompress(&self, stored: &[u8]) -> Result<Vec<u8>, CodecError> {
            Ok(stored.to_vec())
        }
    }

    let root = scratch_dir("sqlite-atomic");
    let dir = root.join("agents/a");
    let mut log = SqliteEngine::new()
        .open(&dir, CodecSet::new(CodecTag(99), Arc::new(Picky)))
        .unwrap();
    let ok = NewItem {
        turn: None,
        kind: 1,
        ts_ms: 1,
        key: None,
        body: b"fine".to_vec(),
    };
    let bad = NewItem {
        turn: None,
        kind: 1,
        ts_ms: 2,
        key: None,
        body: vec![1, 0, 1],
    };
    assert_eq!(log.append(std::slice::from_ref(&ok)).unwrap(), 1);
    assert!(
        log.append(&[ok.clone(), bad, ok.clone()]).is_err(),
        "a batch with a body that cannot be stored is refused"
    );
    assert_eq!(
        log.last_seq().unwrap(),
        1,
        "all or none: the items before the failure were not kept"
    );
    assert_eq!(
        log.append(std::slice::from_ref(&ok)).unwrap(),
        2,
        "and the next position is the next one"
    );
    drop(log);
    std::fs::remove_dir_all(root).unwrap();
}

/// The keys that begin with a prefix are read from the key index between the prefix and the
/// least key above them all; the keys just outside that stretch stay outside it.
#[test]
fn a_key_prefix_reads_exactly_the_keys_that_begin_with_it() {
    let root = scratch_dir("sqlite-prefix");
    let mut log = SqliteEngine::new()
        .open(&root.join("agents/a"), standard_set("none").unwrap())
        .unwrap();
    let keys = [
        "u-task-goal",
        "u-task-goal-1",
        "u-task-goal.",
        "u-task-goal-",
        "u-task-goam",
        "u-task-goal-\u{10FFFF}",
        "z\u{10FFFF}",
        "z\u{10FFFF}a",
        "{",
    ];
    let items: Vec<NewItem> = keys
        .iter()
        .map(|key| NewItem {
            turn: None,
            kind: 100,
            ts_ms: 1,
            key: Some((*key).to_owned()),
            body: Vec::new(),
        })
        .collect();
    log.append(&items).unwrap();
    let found = |prefix: &str| -> Vec<String> {
        log.with_key_prefix(prefix, Kinds::only(100))
            .unwrap()
            .into_iter()
            .filter_map(|item| item.key)
            .collect()
    };
    assert_eq!(
        found("u-task-goal-"),
        ["u-task-goal-1", "u-task-goal-", "u-task-goal-\u{10FFFF}"]
    );
    assert_eq!(found("z\u{10FFFF}"), ["z\u{10FFFF}", "z\u{10FFFF}a"]);
    assert_eq!(found("\u{10FFFF}"), Vec::<String>::new());
    assert!(
        log.with_key_prefix("u-task-goal-", Kinds::only(101))
            .unwrap()
            .is_empty(),
        "only the kinds asked for"
    );
    drop(log);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_log_from_a_newer_build_is_refused() {
    let root = scratch_dir("sqlite-newer");
    let dir = root.join("agents/a");
    drop(
        SqliteEngine::new()
            .open(&dir, standard_set("none").unwrap())
            .unwrap(),
    );
    let conn = rusqlite::Connection::open(dir.join(LOG_FILE)).unwrap();
    conn.execute_batch("PRAGMA user_version=999;").unwrap();
    drop(conn);
    assert!(
        SqliteEngine::new()
            .open(&dir, standard_set("none").unwrap())
            .is_err(),
        "older code does not open a newer log"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn sqlite_passes_the_key_value_suite() {
    let root = scratch_dir("sqlite-kv");
    key_value_conformance(
        &SqliteKeyValue::new(),
        &root.join("a/fleet.db"),
        &root.join("b/fleet.db"),
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_failed_key_value_batch_rolls_back_prior_writes_on_reopen() {
    use clarp_ports::kv::KeyValueEngine;
    let root = scratch_dir("kv-aborted-batch");
    let db = root.join("fleet.db");
    let engine = SqliteKeyValue;
    let mut store = engine.open(&db).unwrap();
    store.put("settings", "first", b"old").unwrap();
    rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TRIGGER reject_second BEFORE INSERT ON kv WHEN NEW.key='second' BEGIN SELECT RAISE(ABORT,'cut'); END;").unwrap();
    assert!(
        store
            .put_together(&[
                ("settings".into(), "first".into(), Some(b"new".to_vec())),
                ("settings".into(), "second".into(), Some(b"value".to_vec()))
            ])
            .is_err()
    );
    drop(store);
    let reopened = engine.open(&db).unwrap();
    assert_eq!(
        reopened.list("settings").unwrap(),
        vec![("first".to_string(), b"old".to_vec())]
    );
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_kind_removes_obsolete_rows_preserving_latest_and_last_seq() {
    let root = scratch_dir("sqlite-prune-kind");
    let dir = root.join("agents/a");
    let mut log = SqliteEngine::new()
        .open(&dir, standard_set("none").unwrap())
        .unwrap();
    let mut batch = Vec::new();
    for i in 0..100 {
        batch.push(NewItem::new(
            2,
            1_000 + i,
            format!("{{\"offset\":{i}}}").into_bytes(),
        ));
    }
    let last = log.append(&batch).unwrap();
    assert_eq!(last, 100);
    let removed = log.prune_kind(2, 8).unwrap();
    assert_eq!(removed, 92);
    assert_eq!(log.last_seq().unwrap(), 100, "last_seq must not move");
    let remaining = log.read_after(0, Kinds::only(2), 100).unwrap();
    assert_eq!(remaining.len(), 8);
    assert_eq!(remaining.first().unwrap().seq, 93);
    assert_eq!(remaining.last().unwrap().seq, 100);
    drop(log);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn reclaim_pending_fds_drains_deferred_read_only_descriptor() {
    let root = scratch_dir("sqlite-reclaim-fds");
    let dir = root.join("agents/a");
    let codecs = standard_set("none").unwrap();
    let engine = SqliteEngine::new();
    let mut seed = engine.open(&dir, codecs.clone()).unwrap();
    seed.append(&[NewItem::new(1, 1, b"{}".to_vec())]).unwrap();
    drop(seed);

    let log_file = dir.join(LOG_FILE);
    let open_log_fds = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter(|entry| {
                std::fs::read_link(entry.path())
                    .map(|target| target == log_file)
                    .unwrap_or(false)
            })
            .count()
    };

    let ro = engine.read_committed(&dir, codecs.clone()).unwrap();
    let mut rw = engine.open(&dir, codecs).unwrap();
    assert!(open_log_fds() >= 2);
    drop(ro);
    rw.reclaim_pending_fds().unwrap();
    assert_eq!(
        open_log_fds(),
        1,
        "reclaim_pending_fds must release the deferred read-only descriptor"
    );
    assert_eq!(rw.last_seq().unwrap(), 1);
    drop(rw);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_seqs_deletes_only_historical_rows_and_never_moves_last_seq() {
    let root = scratch_dir("sqlite-prune-seqs");
    let dir = root.join("agents/a");
    let mut log = SqliteEngine::new()
        .open(&dir, standard_set("zstd").unwrap())
        .unwrap();
    let batch: Vec<NewItem> = (1..=10)
        .map(|i| NewItem::new(301, 1_000 + i, format!("{{\"rev\":{i}}}").into_bytes()))
        .collect();
    assert_eq!(log.append(&batch).unwrap(), 10);
    // Asking to prune seq 0 and tail seq 10 must be safely ignored.
    let removed = log.prune_seqs(&[0, 2, 4, 6, 10]).unwrap();
    assert_eq!(removed, 3);
    assert_eq!(log.last_seq().unwrap(), 10);
    let seqs: Vec<u64> = log
        .read_after(0, Kinds::only(301), 20)
        .unwrap()
        .into_iter()
        .map(|item| item.seq)
        .collect();
    assert_eq!(seqs, vec![1, 3, 5, 7, 8, 9, 10]);
    drop(log);
    let reopened = SqliteEngine::new()
        .open(&dir, standard_set("zstd").unwrap())
        .unwrap();
    assert_eq!(reopened.last_seq().unwrap(), 10);
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn tiny_payloads_skip_zstd_framing_while_large_payloads_compress() {
    let root = scratch_dir("sqlite-compact-codec");
    let dir = root.join("agents/a");
    let mut log = SqliteEngine::new()
        .open(&dir, standard_set("zstd").unwrap())
        .unwrap();
    let tiny = b"46719".to_vec();
    let large = b"repetitive structured json log payload ".repeat(40);
    log.append(&[
        NewItem::new(800, 1, tiny.clone()),
        NewItem::new(101, 2, large.clone()),
    ])
    .unwrap();
    let items = log.read_after(0, Kinds::ALL, 10).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].body, tiny);
    assert_eq!(items[1].body, large);
    drop(log);

    // Inspect stored codec tags directly: tiny row uses tag 0 (uncompressed), large uses tag 1 (zstd).
    let conn = rusqlite::Connection::open(dir.join(LOG_FILE)).unwrap();
    let codecs: Vec<(i64, i64, usize)> = conn
        .prepare("SELECT seq, codec, LENGTH(body) FROM item ORDER BY seq")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(codecs[0], (1, 0, tiny.len()));
    assert_eq!(codecs[1].1, 1);
    assert!(codecs[1].2 < large.len());
    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn read_before_filtered_skips_superseded_keys_before_decoding_bodies() {
    let root = scratch_dir("sqlite-filtered-replay");
    let dir = root.join("agents/a");
    let mut log = SqliteEngine::new()
        .open(&dir, standard_set("zstd").unwrap())
        .unwrap();
    log.append(&[
        NewItem::new(400, 1, b"old-a".to_vec()).keyed("art-a"),
        NewItem::new(400, 2, b"old-b".to_vec()).keyed("art-b"),
        NewItem::new(400, 3, b"new-a".to_vec()).keyed("art-a"),
        NewItem::new(400, 4, b"unkeyed".to_vec()),
        NewItem::new(400, 5, b"new-b".to_vec()).keyed("art-b"),
    ])
    .unwrap();
    drop(log);

    // Corrupt the stored codec tag of the superseded rows (seq 1 & 2): if `read_before_filtered`
    // tried to decompress them, decoding would fail with an error.
    let conn = rusqlite::Connection::open(dir.join(LOG_FILE)).unwrap();
    conn.execute("UPDATE item SET codec = 999 WHERE seq IN (1, 2)", [])
        .unwrap();
    drop(conn);

    let log = SqliteEngine::new()
        .open(&dir, standard_set("zstd").unwrap())
        .unwrap();
    let mut seen = std::collections::HashSet::new();
    let (items, scanned, oldest) = log
        .read_before_filtered(u64::MAX, 400, 10, &mut |key| match key {
            Some(k) => seen.insert(k.to_owned()),
            None => true,
        })
        .unwrap();
    assert_eq!(scanned, 5);
    assert_eq!(oldest, Some(1));
    let got: Vec<(u64, &[u8])> = items
        .iter()
        .map(|item| (item.seq, item.body.as_slice()))
        .collect();
    assert_eq!(
        got,
        vec![
            (5, b"new-b".as_slice()),
            (4, b"unkeyed".as_slice()),
            (3, b"new-a".as_slice()),
        ]
    );
    drop(log);
    std::fs::remove_dir_all(root).unwrap();
}
