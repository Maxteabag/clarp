//! SQLite-backed key-value engine for fleet, gallery, teams, and auxiliary tables.

use std::path::Path;

use clarp_ports::kv::{KeyValue, KeyValueEngine, StoreError, Write};
use rusqlite::{Connection, OpenFlags, params};

use crate::{ensure_wal_mode, vacuum, writer_flags};

pub(crate) const KV_SCHEMA_VERSION: i64 = 1;

pub(crate) const KV_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv(
    tbl   TEXT NOT NULL,
    key   TEXT NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(tbl, key)
) STRICT, WITHOUT ROWID;
";

/// The fleet's tables in one SQLite file. Durable as the log is: a `put` that returned is on disk.
#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteKeyValue;

impl SqliteKeyValue {
    pub fn new() -> Self {
        Self
    }

    /// Reads and updates an existing fleet store under the same write transaction.
    /// The update is prepared from the store's current rows and is kept all at once.
    pub fn update_existing<T>(
        path: &Path,
        update: impl FnOnce(&dyn KeyValue) -> Result<(Vec<Write>, T), StoreError>,
    ) -> Result<T, StoreError> {
        let tables = existing_tables(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // On any error, closing this connection rolls the transaction back.
        tables
            .conn
            .execute_batch("PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;")
            .map_err(failed)?;
        let (writes, result) = update(&tables)?;
        apply_writes(&tables.conn, &writes)?;
        tables.conn.execute_batch("COMMIT;").map_err(failed)?;
        Ok(result)
    }

    /// Read one snapshot of an existing fleet store without permitting row updates.
    pub fn read_existing<T>(
        path: &Path,
        read: impl FnOnce(&dyn KeyValue) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let tables = existing_tables(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        tables
            .conn
            .execute_batch("PRAGMA query_only=ON; BEGIN;")
            .map_err(failed)?;
        read(&tables)
    }
}

pub(crate) fn kv_cache_size_kib(path: &Path) -> i64 {
    if path.file_name().and_then(|name| name.to_str()) == Some("fleet.db") {
        vacuum::FLEET_CACHE_SIZE_KIB
    } else {
        vacuum::SMALL_DB_CACHE_SIZE_KIB
    }
}

fn existing_tables(path: &Path, mode: OpenFlags) -> Result<SqliteTables, StoreError> {
    let conn = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(failed)?;
    vacuum::apply_reader_pragmas(&conn, kv_cache_size_kib(path)).map_err(failed)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(failed)?;
    if version != KV_SCHEMA_VERSION {
        return Err(StoreError("unexpected fleet store schema".into()));
    }
    Ok(SqliteTables {
        conn,
        read_only: !mode.contains(OpenFlags::SQLITE_OPEN_READ_WRITE),
    })
}

fn failed(error: rusqlite::Error) -> StoreError {
    StoreError(error.to_string())
}

impl KeyValueEngine for SqliteKeyValue {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn open(&self, path: &Path) -> Result<Box<dyn KeyValue>, StoreError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| StoreError(format!("{}: {e}", dir.display())))?;
        }
        crate::perms::ensure_private_db_file(path)
            .map_err(|e| StoreError(format!("{}: {e}", path.display())))?;
        let conn = Connection::open_with_flags(path, writer_flags()).map_err(failed)?;
        vacuum::apply_wal_writer_pragmas(&conn, kv_cache_size_kib(path)).map_err(failed)?;
        let _ = vacuum::ensure_incremental_auto_vacuum(&conn);
        ensure_wal_mode(&conn).map_err(failed)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(failed)?;
        match version {
            0 => conn
                .execute_batch(&format!(
                    "{KV_SCHEMA} PRAGMA user_version={KV_SCHEMA_VERSION};"
                ))
                .map_err(failed)?,
            KV_SCHEMA_VERSION => {}
            newer => {
                return Err(StoreError(format!(
                    "{} has schema {newer}, this build reads schema {KV_SCHEMA_VERSION}",
                    path.display()
                )));
            }
        }
        Ok(Box::new(SqliteTables {
            conn,
            read_only: false,
        }))
    }
}

struct SqliteTables {
    conn: Connection,
    read_only: bool,
}

impl Drop for SqliteTables {
    fn drop(&mut self) {
        if !self.read_only {
            let _ = vacuum::checkpoint_wal_truncate(&self.conn);
        }
    }
}

impl KeyValue for SqliteTables {
    fn get(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT value FROM kv WHERE tbl = ?1 AND key = ?2")
            .map_err(failed)?;
        let mut rows = statement.query(params![table, key]).map_err(failed)?;
        match rows.next().map_err(failed)? {
            Some(row) => Ok(Some(row.get(0).map_err(failed)?)),
            None => Ok(None),
        }
    }

    fn put(&mut self, table: &str, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.conn
            .prepare_cached("INSERT INTO kv(tbl, key, value) VALUES (?1, ?2, ?3) ON CONFLICT(tbl, key) DO UPDATE SET value = excluded.value")
            .map_err(failed)?
            .execute(params![table, key, value])
            .map_err(failed)?;
        Ok(())
    }

    fn put_together(&mut self, writes: &[Write]) -> Result<(), StoreError> {
        if writes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(failed)?;
        apply_writes(&tx, writes)?;
        tx.commit().map_err(failed)
    }

    fn delete(&mut self, table: &str, key: &str) -> Result<bool, StoreError> {
        let removed = self
            .conn
            .prepare_cached("DELETE FROM kv WHERE tbl = ?1 AND key = ?2")
            .map_err(failed)?
            .execute(params![table, key])
            .map_err(failed)?;
        Ok(removed > 0)
    }

    fn list(&self, table: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT key, value FROM kv WHERE tbl = ?1 ORDER BY key")
            .map_err(failed)?;
        let rows = statement
            .query_map(params![table], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(failed)?;
        let mut found = Vec::new();
        for row in rows {
            found.push(row.map_err(failed)?);
        }
        Ok(found)
    }

    fn maintain(&mut self) -> Result<(), StoreError> {
        // Every `kv` query uses the primary key (`tbl, key`) directly, so `PRAGMA optimize`
        // adds random B-tree sampling and fsync without changing any query plan.
        vacuum::maintain_wal_connection(&self.conn, false).map_err(failed)?;
        Ok(())
    }
}

fn apply_writes(conn: &Connection, writes: &[Write]) -> Result<(), StoreError> {
    let mut put = conn
        .prepare_cached("INSERT INTO kv(tbl,key,value) VALUES (?1,?2,?3) ON CONFLICT(tbl,key) DO UPDATE SET value=excluded.value")
        .map_err(failed)?;
    let mut delete = conn
        .prepare_cached("DELETE FROM kv WHERE tbl=?1 AND key=?2")
        .map_err(failed)?;
    for (table, key, value) in writes {
        if let Some(value) = value {
            put.execute(params![table, key, value]).map_err(failed)?;
        } else {
            delete.execute(params![table, key]).map_err(failed)?;
        }
    }
    Ok(())
}
