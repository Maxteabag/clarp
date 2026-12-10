use super::*;

fn source() -> Source {
    Source {
        device: "phone".into(),
        client: "ios".into(),
        build: "500".into(),
        contract: Some(80),
        server_id: "host".into(),
    }
}

fn flash(frames: usize) -> Value {
    json!({
        "event": SCROLL_FLASH, "level": "warning",
        "detail": {
            "chat": "transit-probe", "window": "main", "screen": 812, "rule": "jump_back",
            "frames": (0..frames).map(|t| json!({"t": t, "y": t * 7, "h": 9000, "top": format!("message-{t}-{}", "0".repeat(48)), "g": false})).collect::<Vec<_>>(),
            "events": [{"t": 3, "kind": "reload", "note": "snapshot"}, {"t": 5, "kind": "height", "note": "image"}],
        },
    })
}

#[test]
fn a_scroll_flash_is_kept_like_an_important_event_with_room_for_its_frames() {
    let event = source().event(&flash(60), 1);
    assert!(
        event.kept,
        "IMPORTANT does not match the name, the flash is kept all the same"
    );
    assert_eq!(event.level, "warning");
    let detail = event.detail.unwrap();
    assert!(
        detail.len() > DETAIL_BYTES && detail.len() <= FLASH_DETAIL_BYTES,
        "{}",
        detail.len()
    );
    assert!(!detail.ends_with(MARKER));
    // Another event of the same size is cut at the usual bound.
    let mut other = flash(60);
    other["event"] = json!("scroll_note");
    let other = source().event(&other, 1);
    assert!(!other.kept);
    assert!(other.detail.unwrap().ends_with(MARKER));
}

#[test]
fn flashes_are_counted_by_device_with_the_newest_ones_rule_and_causes() {
    let row = |client: &str, at, rule: &str, kinds: &[&str]| {
        Flash {
        device: format!("{client}-phone"),
        client: client.into(),
        client_build: "1234".into(),
        received_at: at,
        detail: Some(
            json!({"rule": rule, "events": kinds.iter().map(|k| json!({"kind": k})).collect::<Vec<_>>()})
                .to_string(),
        ),
    }
    };
    let by = flashes_by_device(
        &[
            row("ios", 10, "top_flip", &["insert"]),
            row("desktop", 11, "jump_back", &["live"]),
            row("ios", 20, "jump_back", &["reload", "height", "reload"]),
        ],
        |_, _| true,
    );
    let ios = &by[&("ios-phone".to_owned(), "ios".to_owned())];
    assert_eq!(
        (ios.count, ios.first_at, ios.newest_at, ios.rule.as_str()),
        (2, 10, 20, "jump_back")
    );
    assert_eq!(ios.causes, ["reload", "height"]);
    assert_eq!(
        by[&("desktop-phone".to_owned(), "desktop".to_owned())].count,
        1
    );
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir()
            .join(format!("clarp-client-events-{tag}-{}", crate::ids::hex(12)));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pragma_i64(path: &std::path::Path, pragma: &str) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
        .unwrap()
}

fn seed_legacy_db(path: &std::path::Path, total_rows: i64, keep_rows: i64) {
    let mut conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA auto_vacuum=NONE;
         PRAGMA journal_mode=WAL;
         PRAGMA user_version=7;
         CREATE TABLE client_events (
             id INTEGER PRIMARY KEY,
             received_at INTEGER NOT NULL,
             device TEXT NOT NULL,
             client TEXT NOT NULL,
             client_build TEXT NOT NULL,
             client_contract INTEGER,
             server_id TEXT NOT NULL,
             event TEXT NOT NULL,
             level TEXT NOT NULL,
             detail TEXT,
             trace_id TEXT,
             keep INTEGER NOT NULL,
             size INTEGER NOT NULL
         ) STRICT;",
    )
    .unwrap();
    let payload = "x".repeat(3500);
    let tx = conn.transaction().unwrap();
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO client_events
                 (received_at, device, client, client_build, client_contract, server_id,
                  event, level, detail, trace_id, keep, size)
                 VALUES (?1, 'phone', 'ios', '500', 80, 'host', 'log', 'info', ?2, NULL, 1, 3600)",
            )
            .unwrap();
        for i in 0..total_rows {
            stmt.execute(rusqlite::params![10_000_000 + i, payload])
                .unwrap();
        }
    }
    if keep_rows < total_rows {
        tx.execute(
            "DELETE FROM client_events WHERE id <= ?1",
            [total_rows - keep_rows],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
}

#[tokio::test]
async fn desk_enables_incremental_auto_vacuum_and_reclaims_pages_after_prune() {
    let dir = TempDir::new("incremental");
    let path = dir.0.join("client-events.sqlite");
    let desk = Desk::new(path.clone());
    let base_ms = 10_000_000_i64;
    let payload = "p".repeat(3000);
    let rows: Vec<Event> = (0..80)
        .map(|i| Event {
            received_at: base_ms + i,
            device: "phone".into(),
            client: "ios".into(),
            client_build: "500".into(),
            client_contract: Some(80),
            server_id: "host".into(),
            event: "note".into(),
            level: "info".into(),
            detail: Some(payload.clone()),
            trace_id: None,
            kept: false,
        })
        .collect();
    desk.call(move |store| {
        store
            .record(&rows, "phone", base_ms + 100)
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap();

    assert_eq!(pragma_i64(&path, "auto_vacuum"), 2);
    let before_pages = pragma_i64(&path, "page_count");
    assert!(
        before_pages > 40,
        "expected populated DB pages, got {before_pages}"
    );

    let expired_now = base_ms + clarp_store_sqlite::client_events::CONTEXT_MS + 10_000;
    desk.prune(expired_now).await.unwrap();

    let after_pages = pragma_i64(&path, "page_count");
    assert!(
        after_pages < before_pages / 2,
        "expected incremental_vacuum after prune to shrink page_count from {before_pages}, got {after_pages}"
    );
}

#[tokio::test]
async fn desk_migrates_legacy_freelist_heavy_db_without_changing_user_version() {
    let dir = TempDir::new("migrate-legacy");
    let path = dir.0.join("client-events.sqlite");
    seed_legacy_db(&path, 120, 10);

    let before_pages = pragma_i64(&path, "page_count");
    let before_freelist = pragma_i64(&path, "freelist_count");
    assert_eq!(pragma_i64(&path, "auto_vacuum"), 0);
    assert_eq!(pragma_i64(&path, "user_version"), 7);
    assert!(
        before_freelist > before_pages / 2,
        "expected >50% freelist before migration ({before_freelist}/{before_pages})"
    );

    let desk = Desk::new(path.clone());
    let rows = desk
        .call(|store| {
            store
                .read(
                    &Filters {
                        device: None,
                        since_ms: None,
                        level: None,
                        event: None,
                        limit: 50,
                    },
                    10_001_000,
                )
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 10, "live rows must survive one-time VACUUM");

    assert_eq!(pragma_i64(&path, "auto_vacuum"), 2);
    assert_eq!(pragma_i64(&path, "user_version"), 7);
    assert_eq!(pragma_i64(&path, "freelist_count"), 0);
    let after_pages = pragma_i64(&path, "page_count");
    assert!(
        after_pages < before_pages / 2,
        "expected legacy VACUUM to reclaim >50% of pages ({before_pages} -> {after_pages})"
    );
}

#[test]
fn migrate_legacy_auto_vacuum_skips_healthy_db_under_half_freelist() {
    let dir = TempDir::new("healthy-legacy");
    let path = dir.0.join("client-events.sqlite");
    seed_legacy_db(&path, 40, 40);

    assert_eq!(pragma_i64(&path, "auto_vacuum"), 0);
    assert_eq!(pragma_i64(&path, "freelist_count"), 0);
    assert!(!migrate_legacy_auto_vacuum(&path).unwrap());
    assert_eq!(pragma_i64(&path, "auto_vacuum"), 0);
}
