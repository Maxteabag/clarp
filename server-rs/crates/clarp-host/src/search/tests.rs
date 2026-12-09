#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::indexer::cap_indexed_text;
use super::*;

#[test]
fn cap_indexed_text_bounds_oversized_messages_on_utf8_boundaries() {
    let short = "hello world".to_string();
    assert_eq!(cap_indexed_text(short.clone()), short);

    let exact = "a".repeat(MAX_INDEXED_TEXT_BYTES);
    assert_eq!(
        cap_indexed_text(exact.clone()).len(),
        MAX_INDEXED_TEXT_BYTES
    );

    let oversized = "x".repeat(MAX_INDEXED_TEXT_BYTES + 4096);
    let capped = cap_indexed_text(oversized);
    assert_eq!(capped.len(), MAX_INDEXED_TEXT_BYTES);

    // Multi-byte UTF-8 character straddling the 32 KiB boundary is cleanly excluded.
    let mut multibyte = "a".repeat(MAX_INDEXED_TEXT_BYTES - 1);
    multibyte.push('ø'); // 2 bytes in UTF-8
    multibyte.push_str("tail");
    let capped_utf8 = cap_indexed_text(multibyte);
    assert_eq!(capped_utf8.len(), MAX_INDEXED_TEXT_BYTES - 1);
    assert!(capped_utf8.is_ascii());
}

#[tokio::test]
async fn desk_migrates_legacy_search_db_on_background_thread() {
    let unique = format!(
        "clarp-host-search-vacuum-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(SEARCH_DB);

    // Seed a legacy auto_vacuum=NONE search.db with >50% dead freelist.
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             CREATE TABLE hit (
                 id INTEGER PRIMARY KEY,
                 agent_id TEXT NOT NULL,
                 row_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 ts_ms INTEGER NOT NULL,
                 revision INTEGER NOT NULL,
                 UNIQUE (agent_id, row_id)
             ) STRICT;
             CREATE VIRTUAL TABLE words USING fts5(
                 text, tokenize = 'unicode61 remove_diacritics 2'
             );
             CREATE TABLE agent (
                 agent_id TEXT PRIMARY KEY,
                 revision INTEGER NOT NULL,
                 begins_after INTEGER NOT NULL,
                 older_than TEXT,
                 complete INTEGER NOT NULL
             ) STRICT;",
        )
        .unwrap();
        let body = "ephemeral archived helper transcript noise ".repeat(60);
        let tx = db.unchecked_transaction().unwrap();
        for n in 1..=180_i64 {
            tx.execute(
                "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'helper', ?2, 'assistant', ?3, ?4)",
                rusqlite::params![n << 10, format!("h-{n}"), n, n],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO words(rowid, text) VALUES (?1, ?2)",
                rusqlite::params![n << 10, body],
            )
            .unwrap();
        }
        tx.execute(
            "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'kept', 'k-1', 'user', 500, 1)",
            rusqlite::params![500_i64 << 10],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO words(rowid, text) VALUES (?1, 'trondheim harbour report')",
            rusqlite::params![500_i64 << 10],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent(agent_id, revision, begins_after, older_than, complete) VALUES ('kept', 1, 0, 'k-1', 1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        db.execute(
            "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = 'helper')",
            [],
        )
        .unwrap();
        db.execute("DELETE FROM hit WHERE agent_id = 'helper'", [])
            .unwrap();
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    let desk = Desk::new(path.clone());
    // Warm the reader pool before migration to verify pool invalidation after VACUUM.
    let before = desk
        .search(
            "trondheim".to_string(),
            vec!["kept".to_string()],
            10,
            None,
            Whole::Not,
        )
        .await
        .unwrap();
    assert_eq!(before.hits.len(), 1);

    assert!(desk.migrate_legacy_auto_vacuum().await.unwrap());
    assert!(!desk.migrate_legacy_auto_vacuum().await.unwrap());

    let after = desk
        .search(
            "trondheim".to_string(),
            vec!["kept".to_string()],
            10,
            None,
            Whole::Not,
        )
        .await
        .unwrap();
    assert_eq!(after.hits.len(), 1);

    let db = rusqlite::Connection::open(&path).unwrap();
    let av: i64 = db
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    let uv: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(av, 2);
    assert_eq!(uv, 0);
    drop(db);
    drop(desk);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn desk_maintain_truncates_bloated_wal_and_respects_disabled_desk() {
    let dir =
        std::env::temp_dir().join(format!("clarp-search-wal-maintain-{}", crate::ids::hex(8)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let disabled_path = dir.join("disabled-search.db");
    let disabled = Desk::disabled(disabled_path.clone());
    disabled.maintain().await.unwrap();
    assert!(
        !disabled_path.exists(),
        "disabled search desk maintain must not create search.db"
    );

    let path = dir.join("search.db");
    let wal_path = dir.join("search.db-wal");
    let desk = Desk::new(path.clone());
    let body = format!("trondheim fjord {}", "word ".repeat(500));
    let rows: Vec<Row> = (0..60_u64)
        .map(|i| Row {
            row_id: format!("r-{i}"),
            role: "user".to_string(),
            ts_ms: i64::try_from(i).unwrap() + 1_000,
            revision: i + 1,
            text: body.clone(),
        })
        .collect();
    let mark = Mark {
        revision: 60,
        begins_after: 0,
        older_than: Some("r-0".to_string()),
        complete: true,
    };
    desk.apply("agent-1", rows, mark).await.unwrap();
    let wal_before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_before > 64 * 1024,
        "expected search.db-wal >64 KiB before maintain(), got {wal_before} bytes"
    );

    // Warm the reader pool and verify maintain() truncates WAL cleanly without blocking.
    let found_before = desk
        .search(
            "trondheim".to_string(),
            vec!["agent-1".to_string()],
            10,
            None,
            Whole::Not,
        )
        .await
        .unwrap();
    assert_eq!(found_before.hits.len(), 10);

    desk.maintain().await.unwrap();
    let wal_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert_eq!(
        wal_after, 0,
        "search::Desk::maintain() must truncate search.db-wal to 0 bytes"
    );

    let found_after = desk
        .search(
            "trondheim".to_string(),
            vec!["agent-1".to_string()],
            10,
            None,
            Whole::Not,
        )
        .await
        .unwrap();
    assert_eq!(found_after.hits.len(), 10);
    drop(desk);

    let db = rusqlite::Connection::open(&path).unwrap();
    let uv: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(uv, 0);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn desk_maintain_compacts_fragmented_fts5_and_bounds_regrowth() {
    let dir = std::env::temp_dir().join(format!("clarp-search-compact-{}", crate::ids::hex(8)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(SEARCH_DB);

    let desk = Desk::new(path.clone());
    let baseline: Vec<Row> = (1..=600_u64)
        .map(|n| Row {
            row_id: format!("k-{n}"),
            role: "assistant".to_string(),
            ts_ms: i64::try_from(n).unwrap() + 10_000,
            revision: n,
            text: format!("trondheim harbour entry {n} tok{} tok{} ", n % 251, n % 397)
                .repeat(4),
        })
        .collect();
    desk.apply(
        "primary",
        baseline,
        Mark {
            revision: 600,
            begins_after: 0,
            older_than: Some("k-1".to_string()),
            complete: true,
        },
    )
    .await
    .unwrap();
    desk.maintain().await.unwrap();
    let size_after_baseline = std::fs::metadata(&path).unwrap().len();

    for cycle in 0..25_u64 {
        let helper = format!("ephemeral-{cycle}");
        let rows = vec![Row {
            row_id: format!("e-{cycle}"),
            role: "assistant".to_string(),
            ts_ms: i64::try_from(cycle).unwrap() + 50_000,
            revision: 1,
            text: format!("ephemeral helper {cycle} output uniq{cycle} ").repeat(6),
        }];
        desk.apply(
            &helper,
            rows,
            Mark {
                revision: 1,
                begins_after: 0,
                older_than: Some(format!("e-{cycle}")),
                complete: true,
            },
        )
        .await
        .unwrap();
        desk.forget(&helper).await.unwrap();
    }
    desk.maintain().await.unwrap();

    let size_after_churn = std::fs::metadata(&path).unwrap().len();
    assert!(
        size_after_churn <= size_after_baseline + 256 * 1024,
        "search.db regrew unexpectedly after ephemeral churn: baseline={size_after_baseline}B after={size_after_churn}B"
    );
    let found = desk
        .search(
            "harbour".to_string(),
            vec!["primary".to_string()],
            5,
            None,
            Whole::Not,
        )
        .await
        .unwrap();
    assert_eq!(found.hits.len(), 5);
    drop(desk);
    let _ = std::fs::remove_dir_all(&dir);
}
