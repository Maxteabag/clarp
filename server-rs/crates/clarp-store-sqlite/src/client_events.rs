//! The bounded client log. Insertion, context pinning and pruning commit together.
use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS client_events (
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
) STRICT;
CREATE INDEX IF NOT EXISTS client_events_received ON client_events(received_at);
CREATE INDEX IF NOT EXISTS client_events_window ON client_events(keep, received_at);
CREATE INDEX IF NOT EXISTS client_events_device ON client_events(device, id);
CREATE INDEX IF NOT EXISTS client_events_context ON client_events(device, received_at);
";

pub const CONTEXT_MS: i64 = 30 * 60 * 1000;
const MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

pub struct Event {
    pub received_at: i64,
    pub device: String,
    pub client: String,
    pub client_build: String,
    pub client_contract: Option<i64>,
    pub server_id: String,
    pub event: String,
    pub level: String,
    pub detail: Option<String>,
    pub trace_id: Option<String>,
    pub kept: bool,
}

impl Event {
    fn size(&self) -> usize {
        64 + self.event.len()
            + self.detail.as_ref().map_or(0, String::len)
            + self.trace_id.as_ref().map_or(0, String::len)
    }
}

/// Minimal event metadata for the watcher's crash check. Detail is needed
/// only for a stored MetricKit report's counts.
pub struct CrashCandidate {
    pub device: String,
    pub client: String,
    pub build: String,
    pub contract: Option<i64>,
    pub event: String,
    pub report: Option<String>,
}

/// One chat-view scroll flash an app reported (`scroll_flash`): for the watcher's count.
pub struct Flash {
    pub device: String,
    pub client: String,
    /// The build of the app that reported it, as the app said it (`X-Clarp-Client`).
    pub client_build: String,
    pub received_at: i64,
    pub detail: Option<String>,
}

pub struct Query {
    pub device: Option<String>,
    pub since_ms: Option<i64>,
    pub level: Option<String>,
    pub event: Option<String>,
    pub limit: i64,
}

type Counts = (i64, i64);

#[derive(Clone, Default)]
struct Usage {
    total: Counts,
    by_device: HashMap<String, Counts>,
}

const MAINTENANCE_INTERVAL_MS: i64 = 10 * 60 * 1000;

pub struct Store {
    connection: Connection,
    total: Counts,
    per_device: Counts,
    usage: Usage,
    usage_loaded: bool,
    dirty: bool,
    last_maintenance_ms: i64,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .map_err(|error| error.to_string())?;
        }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| error.to_string())?;
        crate::vacuum::apply_wal_writer_pragmas(
            &connection,
            crate::vacuum::SMALL_DB_CACHE_SIZE_KIB,
        )
        .map_err(|error| error.to_string())?;
        let _ = crate::vacuum::ensure_incremental_auto_vacuum(&connection);
        crate::ensure_wal_mode(&connection).map_err(|error| error.to_string())?;
        connection
            .execute_batch(SCHEMA)
            .map_err(|error| error.to_string())?;
        let usage = load_usage(&connection).map_err(|error| error.to_string())?;
        crate::vacuum::shrink_memory(&connection);
        Ok(Self {
            connection,
            total: (50_000, 50 * 1024 * 1024),
            per_device: (20_000, 20 * 1024 * 1024),
            usage,
            usage_loaded: true,
            dirty: false,
            last_maintenance_ms: 0,
        })
    }

    pub fn record(&mut self, rows: &[Event], device: &str, now: i64) -> rusqlite::Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut next = if self.usage_loaded {
            self.usage.clone()
        } else {
            load_usage(&tx)?
        };
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO client_events
                (received_at, device, client, client_build, client_contract, server_id,
                 event, level, detail, trace_id, keep, size)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?;
            for row in rows {
                let row_size = row.size();
                insert.execute(params![
                    row.received_at,
                    row.device,
                    row.client,
                    row.client_build,
                    row.client_contract,
                    row.server_id,
                    row.event,
                    row.level,
                    row.detail,
                    row.trace_id,
                    row.kept,
                    row_size
                ])?;
                let size_i64 = i64::try_from(row_size).unwrap_or(i64::MAX);
                next.add(&row.device, 1, size_i64);
            }
        }
        if rows.iter().any(|row| row.kept) {
            tx.prepare_cached(
                "UPDATE client_events SET keep=1
                        WHERE device=?1 AND keep=0 AND received_at BETWEEN ?2 AND ?3",
            )?
            .execute(params![device, now.saturating_sub(CONTEXT_MS), now])?;
        }
        expire(&tx, now, &mut next)?;
        // A device cannot hold more rows or bytes than the whole log.
        if let Some(&device_usage) = next.by_device.get(device)
            && (device_usage.0 > self.per_device.0 || device_usage.1 > self.per_device.1)
        {
            trim(&tx, Some(device), device_usage, self.per_device, &mut next)?;
        }
        if next.total.0 > self.total.0 || next.total.1 > self.total.1 {
            trim(&tx, None, next.total, self.total, &mut next)?;
        }
        tx.commit()?;
        self.usage = next;
        self.usage_loaded = true;
        self.dirty = true;
        Ok(rows.len())
    }

    fn run_maintenance(&self) {
        let _ = crate::vacuum::maintain_wal_connection(&self.connection, true);
    }

    /// Runs bounded incremental vacuum, non-blocking WAL truncation checkpoint, planner
    /// optimize, and `PRAGMA shrink_memory` on this connection.
    pub fn maintain(&mut self) {
        self.run_maintenance();
        self.dirty = false;
    }

    pub fn prune(&mut self, now: i64) -> rusqlite::Result<()> {
        if self.usage_loaded && self.usage.total.0 == 0 {
            if self.dirty && now.saturating_sub(self.last_maintenance_ms) >= MAINTENANCE_INTERVAL_MS
            {
                self.run_maintenance();
                self.dirty = false;
                self.last_maintenance_ms = now;
            }
            return Ok(());
        }
        // Check via indexed read-only probe before taking a write transaction so idle 30s ticks
        // do not churn WAL frames or checkpoints when nothing has expired.
        let has_expired: bool = self
            .connection
            .prepare_cached(
                "SELECT EXISTS(\
                    SELECT 1 FROM client_events WHERE received_at < ?1 \
                    UNION ALL \
                    SELECT 1 FROM client_events WHERE keep=0 AND received_at < ?2 \
                    LIMIT 1\
                )",
            )?
            .query_row(
                params![
                    now.saturating_sub(MAX_AGE_MS),
                    now.saturating_sub(CONTEXT_MS)
                ],
                |row| row.get(0),
            )?;
        if !has_expired {
            if self.dirty && now.saturating_sub(self.last_maintenance_ms) >= MAINTENANCE_INTERVAL_MS
            {
                self.run_maintenance();
                self.dirty = false;
                self.last_maintenance_ms = now;
            }
            return Ok(());
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut next = if self.usage_loaded {
            self.usage.clone()
        } else {
            load_usage(&tx)?
        };
        expire(&tx, now, &mut next)?;
        tx.commit()?;
        self.usage = next;
        self.usage_loaded = true;
        self.run_maintenance();
        self.dirty = false;
        self.last_maintenance_ms = now;
        Ok(())
    }

    pub fn crash_candidates(&self, since: i64, now: i64) -> rusqlite::Result<Vec<CrashCandidate>> {
        let mut select = self.connection.prepare_cached(
            "SELECT device, client, client_build, client_contract, event,
                    CASE WHEN event = 'metrickit_report' THEN detail END
             FROM client_events
             WHERE received_at BETWEEN ?1 AND ?2
               AND device NOT IN ('', 'administrator', 'local', 'unknown')
               AND (event = 'metrickit_report' OR event LIKE '%crash%'
                    OR event LIKE '%fatal%' OR event LIKE '%uncaught%')
             ORDER BY received_at, id",
        )?;
        let rows = select.query_map(params![since, now], |row| {
            Ok(CrashCandidate {
                device: row.get(0)?,
                client: row.get(1)?,
                build: row.get(2)?,
                contract: row.get(3)?,
                event: row.get(4)?,
                report: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// The chat-view scroll flashes apps reported in the window, the oldest first.
    pub fn flashes(&self, since: i64, now: i64) -> rusqlite::Result<Vec<Flash>> {
        let mut select = self.connection.prepare_cached(
            "SELECT device, client, client_build, received_at, detail FROM client_events
             WHERE received_at BETWEEN ?1 AND ?2 AND event = 'scroll_flash'
             ORDER BY received_at, id",
        )?;
        let rows = select.query_map(params![since, now], |row| {
            Ok(Flash {
                device: row.get(0)?,
                client: row.get(1)?,
                client_build: row.get(2)?,
                received_at: row.get(3)?,
                detail: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    pub fn read(&mut self, query: &Query, now: i64) -> rusqlite::Result<Vec<Event>> {
        let max_age_cutoff = now.saturating_sub(MAX_AGE_MS);
        let context_cutoff = now.saturating_sub(CONTEXT_MS);
        // Use `+received_at` so SQLite walks newest-first by `id DESC` (or `client_events_device(device, id)`)
        // and stops at `LIMIT ?5` instead of scanning the 7-day `received_at` index into a temp sort.
        let sql = if query.device.is_some() {
            "SELECT
            received_at, device, client, client_build, client_contract, server_id,
            event, level, detail, trace_id, keep FROM client_events
            WHERE device = ?1
              AND +received_at >= ?6 AND (keep != 0 OR +received_at >= ?7)
              AND (?2 IS NULL OR +received_at >= ?2)
              AND (?3 IS NULL OR event = ?3)
              AND (?4 IS NULL OR level = ?4
                OR (?4 IN ('error','warning') AND level IN ('error','fault','critical','fatal'))
                OR (?4 = 'warning' AND level = 'warn'))
            ORDER BY id DESC LIMIT ?5"
        } else {
            "SELECT
            received_at, device, client, client_build, client_contract, server_id,
            event, level, detail, trace_id, keep FROM client_events
            WHERE ?1 IS NULL
              AND +received_at >= ?6 AND (keep != 0 OR +received_at >= ?7)
              AND (?2 IS NULL OR +received_at >= ?2)
              AND (?3 IS NULL OR event = ?3)
              AND (?4 IS NULL OR level = ?4
                OR (?4 IN ('error','warning') AND level IN ('error','fault','critical','fatal'))
                OR (?4 = 'warning' AND level = 'warn'))
            ORDER BY id DESC LIMIT ?5"
        };
        let mut select = self.connection.prepare_cached(sql)?;
        let rows = select.query_map(
            params![
                query.device,
                query.since_ms,
                query.event,
                query.level,
                query.limit,
                max_age_cutoff,
                context_cutoff
            ],
            |row| {
                Ok(Event {
                    received_at: row.get(0)?,
                    device: row.get(1)?,
                    client: row.get(2)?,
                    client_build: row.get(3)?,
                    client_contract: row.get(4)?,
                    server_id: row.get(5)?,
                    event: row.get(6)?,
                    level: row.get(7)?,
                    detail: row.get(8)?,
                    trace_id: row.get(9)?,
                    kept: row.get(10)?,
                })
            },
        )?;
        let mut rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }
}

impl Usage {
    fn add(&mut self, device: &str, count: i64, bytes: i64) {
        self.total.0 += count;
        self.total.1 += bytes;
        if let Some(entry) = self.by_device.get_mut(device) {
            entry.0 += count;
            entry.1 += bytes;
        } else {
            self.by_device.insert(device.to_owned(), (count, bytes));
        }
    }

    fn sub(&mut self, device: &str, count: i64, bytes: i64) {
        self.total.0 = (self.total.0 - count).max(0);
        self.total.1 = (self.total.1 - bytes).max(0);
        if let Some(entry) = self.by_device.get_mut(device) {
            entry.0 = (entry.0 - count).max(0);
            entry.1 = (entry.1 - bytes).max(0);
            if entry.0 == 0 {
                self.by_device.remove(device);
            }
        }
    }
}

fn load_usage(db: &Connection) -> rusqlite::Result<Usage> {
    let mut select = db.prepare_cached(
        "SELECT device, COUNT(*), COALESCE(SUM(size), 0) FROM client_events GROUP BY device",
    )?;
    let mut rows = select.query([])?;
    let mut usage = Usage::default();
    while let Some(row) = rows.next()? {
        let device: String = row.get(0)?;
        let count: i64 = row.get(1)?;
        let bytes: i64 = row.get(2)?;
        usage.total.0 += count;
        usage.total.1 += bytes;
        usage.by_device.insert(device, (count, bytes));
    }
    Ok(usage)
}

fn expire(db: &Connection, now: i64, usage: &mut Usage) -> rusqlite::Result<()> {
    {
        let mut stmt = db.prepare_cached(
            "DELETE FROM client_events WHERE received_at < ?1 RETURNING device, size",
        )?;
        let mut rows = stmt.query([now.saturating_sub(MAX_AGE_MS)])?;
        while let Some(row) = rows.next()? {
            let dev = row.get_ref(0)?.as_str()?;
            let sz: i64 = row.get(1)?;
            usage.sub(dev, 1, sz);
        }
    }
    {
        let mut stmt = db.prepare_cached(
            "DELETE FROM client_events WHERE keep=0 AND received_at < ?1 RETURNING device, size",
        )?;
        let mut rows = stmt.query([now.saturating_sub(CONTEXT_MS)])?;
        while let Some(row) = rows.next()? {
            let dev = row.get_ref(0)?.as_str()?;
            let sz: i64 = row.get(1)?;
            usage.sub(dev, 1, sz);
        }
    }
    Ok(())
}

/// Trim the given scope and update running usage totals for every removed row.
fn trim(
    db: &Connection,
    device: Option<&str>,
    (count, bytes): Counts,
    (max_events, max_bytes): Counts,
    usage: &mut Usage,
) -> rusqlite::Result<()> {
    if count <= max_events && bytes <= max_bytes {
        return Ok(());
    }
    let select_sql = if device.is_some() {
        "SELECT id, size FROM client_events WHERE device = ?1 ORDER BY id"
    } else {
        "SELECT id, size FROM client_events WHERE ?1 IS NULL ORDER BY id"
    };
    let (mut removed, mut freed) = (0_i64, 0_i64);
    // Oldest first: once both limits fit, younger rows cannot change the cutoff.
    let cutoff = {
        let mut select = db.prepare_cached(select_sql)?;
        let mut rows = select.query([device])?;
        let mut cutoff = None;
        while let Some(row) = rows.next()? {
            removed += 1;
            freed += row.get::<_, i64>(1)?;
            if count - removed <= max_events && bytes - freed <= max_bytes {
                cutoff = Some(row.get::<_, i64>(0)?);
                break;
            }
        }
        cutoff
    };
    if let Some(cutoff) = cutoff {
        let delete_sql = if device.is_some() {
            "DELETE FROM client_events WHERE device = ?1 AND id <= ?2 RETURNING device, size"
        } else {
            "DELETE FROM client_events WHERE ?1 IS NULL AND id <= ?2 RETURNING device, size"
        };
        let mut delete = db.prepare_cached(delete_sql)?;
        let mut rows = delete.query(params![device, cutoff])?;
        while let Some(row) = rows.next()? {
            let dev = row.get_ref(0)?.as_str()?;
            let sz: i64 = row.get(1)?;
            usage.sub(dev, 1, sz);
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_scroll_flashes_of_a_window_are_read_in_order() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        let mut store = Store {
            connection,
            total: (100, 1_000_000),
            per_device: (100, 1_000_000),
            usage: Usage::default(),
            usage_loaded: false,
            dirty: false,
            last_maintenance_ms: 0,
        };
        let event = |name: &str, client: &str, received_at| Event {
            received_at,
            device: "phone".into(),
            event: name.into(),
            kept: true,
            client: client.into(),
            client_build: String::new(),
            client_contract: None,
            server_id: String::new(),
            level: "warning".into(),
            detail: Some("{\"rule\":\"jump_back\"}".into()),
            trace_id: None,
        };
        let rows = [
            event("scroll_flash", "ios", 10),
            event("app_crash", "ios", 11),
            event("scroll_flash", "desktop", 12),
            event("scroll_flash", "ios", 50),
        ];
        store.record(&rows, "phone", 60).unwrap();
        let read = store.flashes(10, 20).unwrap();
        let seen: Vec<_> = read
            .iter()
            .map(|f| (f.device.as_str(), f.client.as_str(), f.received_at))
            .collect();
        assert_eq!(seen, [("phone", "ios", 10), ("phone", "desktop", 12)]);
        assert_eq!(read[0].detail.as_deref(), Some("{\"rule\":\"jump_back\"}"));
    }

    #[test]
    fn client_events_pin_context_and_enforce_age_count_and_byte_limits() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        let mut store = Store {
            connection,
            total: (3, 1_000_000),
            per_device: (2, 1_000_000),
            usage: Usage::default(),
            usage_loaded: false,
            dirty: false,
            last_maintenance_ms: 0,
        };
        let query = Query {
            device: None,
            since_ms: None,
            level: None,
            event: None,
            limit: 20,
        };
        let event = |device: &str, name: &str, received_at, kept| Event {
            received_at,
            device: device.into(),
            event: name.into(),
            kept,
            client: String::new(),
            client_build: String::new(),
            client_contract: None,
            server_id: String::new(),
            level: String::new(),
            detail: None,
            trace_id: None,
        };
        let at = 2 * MAX_AGE_MS;
        store
            .record(&[event("one", "before", at, false)], "one", at)
            .unwrap();
        store
            .record(&[event("two", "unrelated", at, false)], "two", at)
            .unwrap();
        store
            .record(&[event("one", "crash", at + 1, true)], "one", at + 1)
            .unwrap();
        let aged = at + CONTEXT_MS + 2;
        let rows = store.read(&query, aged).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (&*row.event, row.kept))
                .collect::<Vec<_>>(),
            [("before", true), ("crash", true)]
        );
        store
            .record(&[event("one", "after", aged, false)], "one", aged)
            .unwrap();
        store
            .record(
                &[
                    event("two", "new", aged, false),
                    event("two", "newest", aged, false),
                ],
                "two",
                aged,
            )
            .unwrap();
        let rows = store.read(&query, aged).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.event.as_str())
                .collect::<Vec<_>>(),
            ["after", "new", "newest"]
        );
        store.total = (3, 140);
        store.per_device = (2, 90);
        store
            .record(&[event("two", "last", aged, true)], "two", aged)
            .unwrap();
        let rows = store.read(&query, aged).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.event.as_str())
                .collect::<Vec<_>>(),
            ["after", "last"]
        );
        assert!(
            store
                .read(&query, aged + MAX_AGE_MS + 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn prune_drains_incremental_vacuum_and_shrinks_page_count() {
        let dir =
            std::env::temp_dir().join(format!("clarp-client-events-vacuum-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client-events.sqlite");

        let mut store = Store::open(&path).unwrap();
        let av: i64 = store
            .connection
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(av, 2);
        let cache_size: i64 = store
            .connection
            .query_row("PRAGMA cache_size", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cache_size, crate::vacuum::SMALL_DB_CACHE_SIZE_KIB);
        let journal_limit: i64 = store
            .connection
            .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_limit, crate::vacuum::WAL_JOURNAL_SIZE_LIMIT_BYTES);

        let base_ms = 1_700_000_000_000_i64;
        let detail = "x".repeat(3000);
        let rows: Vec<Event> = (0..180)
            .map(|i| Event {
                received_at: base_ms + i,
                device: "phone".into(),
                client: "ios".into(),
                client_build: "1".into(),
                client_contract: Some(233),
                server_id: "srv".into(),
                event: "noise".into(),
                level: "info".into(),
                detail: Some(detail.clone()),
                trace_id: None,
                kept: false,
            })
            .collect();
        store.record(&rows, "phone", base_ms + 200).unwrap();
        let pages_before: i64 = store
            .connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert!(pages_before > 100);

        store.prune(base_ms + CONTEXT_MS + 10_000).unwrap();
        let pages_after: i64 = store
            .connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert!(
            pages_after < pages_before / 2,
            "expected Store::prune to drain incremental_vacuum from {pages_before} pages, got {pages_after}"
        );
        let wal_len =
            std::fs::metadata(dir.join("client-events.sqlite-wal")).map_or(0, |m| m.len());
        assert_eq!(
            wal_len, 0,
            "expected Store::prune maintenance to truncate client-events.sqlite-wal"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
