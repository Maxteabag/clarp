#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clarp_codec::standard_set;
use clarp_ports::kv::KeyValueEngine;
use clarp_ports::log::{Kinds, LogEngine, NewItem, Seq};
use rusqlite::{Connection, OpenFlags, params};

use crate::kv::{KV_SCHEMA, KV_SCHEMA_VERSION, kv_cache_size_kib};
use crate::{
    CompactLogReport, CompactLogSpec, ConsolidatedKeyPayload, INDEXES_V2, LOG_FILE, SCHEMA_V1,
    SCHEMA_VERSION, SQL_INSERT_ITEM, SQL_MAX_SEQ, SqliteEngine, SqliteKeyValue, compact_log,
    vacuum,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "clarp-log-compact-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pragma(conn: &Connection, name: &str) -> i64 {
    conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .unwrap()
}

#[test]
fn compact_log_prunes_superseded_keys_consolidates_deltas_and_migrates_legacy_db() {
    for initial_user_version in [1_i64, SCHEMA_VERSION] {
        let scratch = Scratch::new(&format!("legacy-v{initial_user_version}"));
        let db_path = scratch.0.join(LOG_FILE);
        let codecs = standard_set("none").unwrap();

        // Seed a legacy auto_vacuum=NONE database with the requested user_version.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             {SCHEMA_V1}
             {}
             PRAGMA user_version={initial_user_version};",
            if initial_user_version >= SCHEMA_VERSION {
                INDEXES_V2
            } else {
                ""
            }
        ))
        .unwrap();

        let mut seq = 0_i64;
        let mut push = |kind: i64, key: Option<&str>, body: &[u8]| -> i64 {
            seq += 1;
            conn.execute(
                SQL_INSERT_ITEM,
                params![seq, Option::<i64>::None, kind, seq * 10, key, 0_i64, body],
            )
            .unwrap();
            seq
        };

        // Conversation rows must stay untouched.
        let msg_seq = push(100, Some("m-1"), b"{\"text\":\"hello\"}");
        let reply_seq = push(101, Some("r-1"), b"{\"text\":\"world\"}");

        // Plan 1 (`g-p1`): 120 bloated deltas ending before max_seq.
        let p1_min_seq = push(400, Some("g-p1"), &vec![b'a'; 4000]);
        for _ in 1..120 {
            push(400, Some("g-p1"), &vec![b'a'; 4000]);
        }

        // Artifacts (`kind = 500`): 60 versions of `a-1` + 1 version of `a-2`.
        for i in 0..60 {
            push(500, Some("a-1"), format!("artifact-v{i}").as_bytes());
        }
        push(500, Some("a-2"), b"artifact-only");

        // Goal ledger (`kind = 800`): 80 superseded counters/tails + 5 unique events & locators.
        for i in 1..=80 {
            push(800, Some("ledger/next"), format!("{i}").as_bytes());
            push(800, Some("ledger/tail/p1"), format!("{i}").as_bytes());
        }
        for i in 1..=5 {
            push(
                800,
                Some(&format!("ledger/event/p1/{i}")),
                format!("ev-{i}").as_bytes(),
            );
            push(
                800,
                Some(&format!("ledger/id/{i}")),
                format!("loc-{i}").as_bytes(),
            );
        }

        // Plan 2 (`g-p2`): 40 bloated deltas ending AT max_seq.
        let p2_min_seq = push(400, Some("g-p2"), &vec![b'b'; 4000]);
        for _ in 1..40 {
            push(400, Some("g-p2"), &vec![b'b'; 4000]);
        }
        let max_seq = seq;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let pages_before = pragma(&conn, "page_count");
        let size_before = std::fs::metadata(&db_path).unwrap().len();
        assert_eq!(pragma(&conn, "auto_vacuum"), 0);
        assert_eq!(pragma(&conn, "user_version"), initial_user_version);
        drop(conn);

        let report = compact_log(
            &scratch.0,
            &codecs,
            CompactLogSpec {
                expected_last_seq: max_seq as Seq,
                superseded_kinds: &[500, 800],
                consolidated_kind: Some((400, "g-")),
            },
            |key, touches_max| {
                Ok(Some(ConsolidatedKeyPayload {
                    consolidated_body: format!("consolidated:{key}").into_bytes(),
                    noop_tail_body: touches_max.then(|| format!("noop:{key}").into_bytes()),
                }))
            },
        )
        .unwrap();

        assert_eq!(report.superseded_removed, 59 + 79 + 79);
        assert_eq!(report.consolidated_removed, 119 + 38);
        assert!(report.migrated_auto_vacuum);

        let after = Connection::open(&db_path).unwrap();
        assert_eq!(pragma(&after, "auto_vacuum"), 2);
        assert_eq!(
            pragma(&after, "user_version"),
            initial_user_version,
            "compaction must never modify PRAGMA user_version"
        );
        assert_eq!(pragma(&after, "freelist_count"), 0);
        let pages_after = pragma(&after, "page_count");
        let size_after = std::fs::metadata(&db_path).unwrap().len();
        assert!(
            pages_after < pages_before / 3,
            "expected >66% page shrink from {pages_before}, got {pages_after}"
        );
        assert!(
            size_after < size_before / 3,
            "expected >66% file shrink from {size_before} B, got {size_after} B"
        );
        drop(after);

        // Reopen via SqliteEngine and verify exact contents and unchanged last_seq.
        let log = SqliteEngine::new()
            .open(&scratch.0, codecs.clone())
            .unwrap();
        assert_eq!(log.last_seq().unwrap(), max_seq as Seq);
        assert_eq!(
            log.find("m-1").unwrap().map(|i| i.seq),
            Some(msg_seq as Seq)
        );
        assert_eq!(
            log.find("r-1").unwrap().map(|i| i.seq),
            Some(reply_seq as Seq)
        );
        assert_eq!(log.find("a-1").unwrap().unwrap().body, b"artifact-v59");
        assert_eq!(log.find("a-2").unwrap().unwrap().body, b"artifact-only");
        assert_eq!(log.read_after(0, Kinds::only(500), 100).unwrap().len(), 2);

        assert_eq!(log.find("ledger/next").unwrap().unwrap().body, b"80");
        assert_eq!(log.find("ledger/tail/p1").unwrap().unwrap().body, b"80");
        for i in 1..=5 {
            assert_eq!(
                log.find(&format!("ledger/event/p1/{i}"))
                    .unwrap()
                    .unwrap()
                    .body,
                format!("ev-{i}").as_bytes()
            );
            assert_eq!(
                log.find(&format!("ledger/id/{i}")).unwrap().unwrap().body,
                format!("loc-{i}").as_bytes()
            );
        }

        let goals = log.read_after(0, Kinds::only(400), 100).unwrap();
        assert_eq!(goals.len(), 3);
        assert_eq!(goals[0].seq, p1_min_seq as Seq);
        assert_eq!(goals[0].key.as_deref(), Some("g-p1"));
        assert_eq!(goals[0].body, b"consolidated:g-p1");
        assert_eq!(goals[1].seq, p2_min_seq as Seq);
        assert_eq!(goals[1].key.as_deref(), Some("g-p2"));
        assert_eq!(goals[1].body, b"consolidated:g-p2");
        assert_eq!(goals[2].seq, max_seq as Seq);
        assert_eq!(goals[2].key.as_deref(), Some("g-p2"));
        assert_eq!(goals[2].body, b"noop:g-p2");
        drop(log);

        // Second compaction pass is a complete idempotent no-op.
        let second = compact_log(
            &scratch.0,
            &codecs,
            CompactLogSpec {
                expected_last_seq: max_seq as Seq,
                superseded_kinds: &[500, 800],
                consolidated_kind: Some((400, "g-")),
            },
            |_, _| panic!("second pass must not rebuild already-compacted plans"),
        )
        .unwrap();
        assert_eq!(second, CompactLogReport::default());
    }
}

#[test]
fn compact_log_drains_incremental_vacuum_on_fresh_log_db() {
    let scratch = Scratch::new("fresh-inc");
    let codecs = standard_set("none").unwrap();
    let mut log = SqliteEngine::new()
        .open(&scratch.0, codecs.clone())
        .unwrap();
    let payload = vec![b'x'; 4000];
    let mut batch = Vec::new();
    for _ in 0..160 {
        batch.push(NewItem::new(500, 1, payload.clone()).keyed("a-big"));
    }
    batch.push(NewItem::new(100, 2, b"tail".to_vec()).keyed("m-tail"));
    let last = log.append(&batch).unwrap();
    drop(log);

    let conn = Connection::open(scratch.0.join(LOG_FILE)).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let pages_before = pragma(&conn, "page_count");
    assert_eq!(pragma(&conn, "auto_vacuum"), 2);
    drop(conn);

    let report = compact_log(
        &scratch.0,
        &codecs,
        CompactLogSpec {
            expected_last_seq: last,
            superseded_kinds: &[500],
            consolidated_kind: None,
        },
        |_, _| Ok(None),
    )
    .unwrap();
    assert_eq!(report.superseded_removed, 159);
    assert!(!report.migrated_auto_vacuum);
    assert!(report.reclaimed_pages >= 100);

    let conn = Connection::open(scratch.0.join(LOG_FILE)).unwrap();
    assert_eq!(pragma(&conn, "user_version"), SCHEMA_VERSION);
    assert!(pragma(&conn, "page_count") < pages_before / 3);
}

#[test]
fn compact_log_skips_when_expected_last_seq_drifted() {
    let scratch = Scratch::new("drifted");
    let codecs = standard_set("none").unwrap();
    let mut log = SqliteEngine::new()
        .open(&scratch.0, codecs.clone())
        .unwrap();
    let last = log
        .append(&[
            NewItem::new(500, 1, b"v1".to_vec()).keyed("a-1"),
            NewItem::new(500, 2, b"v2".to_vec()).keyed("a-1"),
        ])
        .unwrap();
    drop(log);

    let report = compact_log(
        &scratch.0,
        &codecs,
        CompactLogSpec {
            expected_last_seq: last - 1,
            superseded_kinds: &[500],
            consolidated_kind: None,
        },
        |_, _| Ok(None),
    )
    .unwrap();
    assert_eq!(report, CompactLogReport::default());

    let log = SqliteEngine::new().open(&scratch.0, codecs).unwrap();
    assert_eq!(log.read_after(0, Kinds::only(500), 10).unwrap().len(), 2);
}

#[test]
fn sqlite_log_drop_and_compact_truncate_wal_and_kv_uses_bounded_cache_tiers() {
    assert_eq!(
        kv_cache_size_kib(Path::new("/tmp/fleet.db")),
        vacuum::FLEET_CACHE_SIZE_KIB
    );
    assert_eq!(
        kv_cache_size_kib(Path::new("/tmp/gallery.db")),
        vacuum::SMALL_DB_CACHE_SIZE_KIB
    );
    assert_eq!(
        kv_cache_size_kib(Path::new("/tmp/teams.db")),
        vacuum::SMALL_DB_CACHE_SIZE_KIB
    );
    assert_eq!(
        kv_cache_size_kib(Path::new("/tmp/playback-receipts.sqlite")),
        vacuum::SMALL_DB_CACHE_SIZE_KIB
    );

    let scratch = Scratch::new("wal-truncate");
    let codecs = standard_set("none").unwrap();
    let wal_path = scratch.0.join("log.db-wal");

    // 1. Dropping a SqliteLog writer checkpoints & truncates/removes its WAL cleanly.
    let mut log = SqliteEngine::new()
        .open(&scratch.0, codecs.clone())
        .unwrap();
    let payload = vec![b'p'; 4000];
    let batch: Vec<_> = (0..60)
        .map(|i| NewItem::new(100, i + 1, payload.clone()).keyed(format!("m-{i}")))
        .collect();
    let last = log.append(&batch).unwrap();
    let wal_while_open = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_while_open > 64 * 1024,
        "expected non-empty WAL while writer is open, got {wal_while_open}"
    );
    drop(log);
    let wal_after_drop = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert_eq!(
        wal_after_drop, 0,
        "dropping SqliteLog writer must checkpoint and truncate/remove log.db-wal"
    );

    // 2. compact_log truncates a leftover bloated WAL on a dormant log even with 0 rows pruned.
    {
        let conn = Connection::open(scratch.0.join(LOG_FILE)).unwrap();
        conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
        // Pin WAL with a reader while writing so closing writer leaves the bloated WAL on disk.
        let reader = Connection::open_with_flags(
            scratch.0.join(LOG_FILE),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let _: i64 = reader.query_row(SQL_MAX_SEQ, [], |row| row.get(0)).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 1..=40_i64 {
            tx.execute(
                SQL_INSERT_ITEM,
                params![
                    last as i64 + i,
                    Option::<i64>::None,
                    100_i64,
                    1000 + i,
                    format!("extra-{i}"),
                    0_i64,
                    payload
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        drop(conn);
        drop(reader);
    }
    let dormant_last = last + 40;
    let wal_before_compact = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_before_compact > 64 * 1024,
        "expected leftover dormant WAL before compact_log, got {wal_before_compact}"
    );
    let report = compact_log(
        &scratch.0,
        &codecs,
        CompactLogSpec {
            expected_last_seq: dormant_last,
            superseded_kinds: &[],
            consolidated_kind: None,
        },
        |_, _| Ok(None),
    )
    .unwrap();
    assert_eq!(report, CompactLogReport::default());
    assert_eq!(
        std::fs::metadata(&wal_path).map_or(0, |m| m.len()),
        0,
        "compact_log must truncate leftover dormant WAL even when 0 rows were pruned"
    );

    let reopened = SqliteEngine::new().open(&scratch.0, codecs).unwrap();
    assert_eq!(reopened.last_seq().unwrap(), dormant_last);
    assert_eq!(
        reopened.read_after(0, Kinds::only(100), 200).unwrap().len(),
        100
    );
    drop(reopened);

    // 3. SqliteKeyValue::maintain truncates a legacy auto_vacuum=NONE bloated WAL
    //    (such as gallery.db-wal) without altering user_version or losing rows.
    let gallery_path = scratch.0.join("gallery.db");
    let gallery_wal = scratch.0.join("gallery.db-wal");
    {
        let conn = Connection::open(&gallery_path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             {KV_SCHEMA}
             PRAGMA user_version={KV_SCHEMA_VERSION};"
        ))
        .unwrap();
        let reader = Connection::open_with_flags(
            &gallery_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM kv", [], |row| row.get(0))
            .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..80_i64 {
            tx.execute(
                "INSERT INTO kv(tbl, key, value) VALUES ('media', ?1, ?2)",
                params![format!("asset-{i:04}"), payload],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        drop(conn);
        drop(reader);
    }
    assert!(
        std::fs::metadata(&gallery_wal).map_or(0, |m| m.len()) > 128 * 1024,
        "expected bloated gallery.db-wal before maintain()"
    );
    let mut kv = SqliteKeyValue::new().open(&gallery_path).unwrap();
    kv.maintain().unwrap();
    assert_eq!(
        std::fs::metadata(&gallery_wal).map_or(0, |m| m.len()),
        0,
        "SqliteKeyValue::maintain() must truncate bloated gallery.db-wal to 0 bytes"
    );
    assert_eq!(kv.list("media").unwrap().len(), 80);
    drop(kv);
    let check_conn = Connection::open(&gallery_path).unwrap();
    assert_eq!(pragma(&check_conn, "user_version"), KV_SCHEMA_VERSION);
    assert_eq!(pragma(&check_conn, "auto_vacuum"), 0);
}

#[test]
fn above_computes_exact_utf8_prefix_upper_bounds() {
    use crate::above;

    assert_eq!(above(""), None);
    assert_eq!(above("goal-"), Some("goal.".to_string()));
    assert_eq!(above("mø"), Some("mù".to_string()));
    let max_only = char::MAX.to_string();
    assert_eq!(above(&max_only), None);
    let with_max = format!("a{}", char::MAX);
    assert_eq!(above(&with_max), Some("b".to_string()));
    let before_surrogate = "\u{D7FF}";
    assert_eq!(above(before_surrogate), Some("\u{E000}".to_string()));
}

#[cfg(unix)]
#[test]
fn sqlite_stores_enforce_0600_files_and_0700_agent_dirs() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!(
        "clarp-sqlite-perms-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let fleet_path = dir.join("fleet.db");
    let kv = SqliteKeyValue::new().open(&fleet_path).unwrap();
    let fleet_mode = std::fs::metadata(&fleet_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(fleet_mode, 0o600);
    drop(kv);

    let agent_dir = dir.join("agents").join("alpha");
    let log = SqliteEngine::new()
        .open(&agent_dir, clarp_codec::standard_set("none").unwrap())
        .unwrap();
    let dir_mode = std::fs::metadata(&agent_dir).unwrap().permissions().mode() & 0o777;
    let log_mode = std::fs::metadata(agent_dir.join(LOG_FILE))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(log_mode, 0o600);
    drop(log);
    let _ = std::fs::remove_dir_all(&dir);
}
