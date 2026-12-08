//! Each OpenCode or DeepSeek agent keeps its sessions in an OpenCode database of its own, in the
//! agent's folder of the Host's data: `<data>/agents/<agent_id>/opencode/opencode.db`. One
//! database for every agent's server made them wait on each other's writes, and a turn that
//! waited past OpenCode's own five seconds failed (`SQLiteError: database is locked`).
//!
//! The agent's turns, its kept server and everything they start are told the place by two
//! variables ([`env`]): `OPENCODE_DB`, which OpenCode itself reads, and
//! `CLAUDE_PWA_OPENCODE_HOME`, which the Host's reader of OpenCode's sessions reads
//! ([`crate::history::opencode::database`]). Logins stay where OpenCode keeps them, in its own
//! data folder (`auth.json`), shared by every agent as before.
//!
//! An agent that had a conversation in the shared database before it had one of its own takes it
//! along the first time it starts a tool ([`seed`]): a database with the shared one's tables, the
//! rows of the agent's session and of the sessions started from it, and the rows that are of no
//! session.

use rusqlite::Connection;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The variable OpenCode reads for its database: an absolute path is used as it is.
pub const DB_ENV: &str = "OPENCODE_DB";
/// The variable the Host's reader of OpenCode's sessions reads: the folder of `opencode.db`.
pub const HOME_ENV: &str = "CLAUDE_PWA_OPENCODE_HOME";
const FILE: &str = "opencode.db";

/// The agent's OpenCode folder, in its folder of the Host's data (`<data>/agents/<agent_id>`).
pub fn home(agent_dir: &Path) -> PathBuf {
    agent_dir.join("opencode")
}

/// The agent's OpenCode database.
pub fn database(agent_dir: &Path) -> PathBuf {
    home(agent_dir).join(FILE)
}

/// What the agent's turns and its kept server are started with, so that both, and the readers
/// of its sessions, find the agent's own database.
pub fn env(agent_dir: &Path) -> [(String, String); 2] {
    [
        (
            DB_ENV.to_owned(),
            database(agent_dir).to_string_lossy().into_owned(),
        ),
        (
            HOME_ENV.to_owned(),
            home(agent_dir).to_string_lossy().into_owned(),
        ),
    ]
}

/// What [`seed`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seeded {
    /// The agent has its database already.
    There,
    /// There is no shared database to make it from: OpenCode makes the agent's database itself
    /// at its first start.
    Nothing,
    /// The agent's database was made from the shared one, with these sessions of it.
    Made { sessions: usize },
}

/// Makes the agent's database from the shared one (`shared`) when it has none yet: OpenCode's
/// tables as the shared database has them, with the rows of the agent's session `session` (none
/// when it has no session yet) and of the sessions started from it, and every row that is of no
/// session (logins, projects, OpenCode's record of its migrations and its other own records).
/// What it reads is one consistent moment of the shared database, read while OpenCode's servers
/// write it; how long it takes depends on that one session, not on the whole.
///
/// It is made in WAL mode, as OpenCode keeps its database, and with every migration done: two
/// servers that open it at once (the turn's own and the agent's lane) find nothing to change
/// in it, where one of them would otherwise find it locked by the other's change.
///
/// It is made beside the agent's database and linked into place only when it is whole, so a
/// server never opens half of one, and of two that seed at once the first stays.
pub fn seed(shared: &Path, agent_dir: &Path, session: &str) -> Result<Seeded, String> {
    let target = database(agent_dir);
    if target.try_exists().unwrap_or(true) {
        return Ok(Seeded::There);
    }
    // The folder is made in any case: OpenCode makes its database, not the folder it is in.
    let dir = home(agent_dir);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|why| format!("{}: {why}", dir.display()))?;
    if !shared.is_file() {
        return Ok(Seeded::Nothing);
    }
    let part = dir.join(format!(".{FILE}.seed-{}", std::process::id()));
    let leftovers = |part: &Path| {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = part.as_os_str().to_owned();
            name.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(name));
        }
    };
    leftovers(&part);
    // Should the agent's rows not be copied, the whole shared database is: a database OpenCode
    // made anew here would hold none of the agent's conversation.
    let made = make(shared, &part, session).or_else(|why| {
        leftovers(&part);
        whole(shared, &part).map_err(|whole| format!("{why}; and copied whole: {whole}"))
    });
    let placed = made.and_then(|sessions| {
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))
            .map_err(|why| why.to_string())?;
        match std::fs::hard_link(&part, &target) {
            Ok(()) => Ok(Seeded::Made { sessions }),
            Err(why) if why.kind() == std::io::ErrorKind::AlreadyExists => Ok(Seeded::There),
            Err(why) => Err(format!("{}: {why}", target.display())),
        }
    });
    leftovers(&part);
    placed
}

/// A file's name as SQLite reads it in a URI.
fn uri(path: &Path) -> String {
    let mut out = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'%' | b'?' | b'#' => out.push_str(&format!("%{byte:02X}")),
            _ => out.push(char::from(*byte)),
        }
    }
    out + "?mode=ro"
}

/// Writes the agent's database at `part` (see [`seed`]). Says how many sessions it holds.
fn make(shared: &Path, part: &Path, session: &str) -> Result<usize, String> {
    let db = Connection::open(part).map_err(|why| format!("{}: {why}", part.display()))?;
    db.busy_timeout(Duration::from_secs(30))
        .map_err(|why| why.to_string())?;
    let run = |sql: &str| db.execute_batch(sql).map_err(|why| format!("{sql}: {why}"));
    db.execute("ATTACH DATABASE ?1 AS src", [uri(shared)])
        .map_err(|why| format!("{}: {why}", shared.display()))?;
    // The rows are those of a database that is whole already, copied table by table in an order
    // its keys do not follow: they are not checked as each table is filled.
    run("PRAGMA foreign_keys = OFF")?;
    // One transaction: everything is read from one moment of the shared database.
    run("BEGIN")?;
    let schema: Vec<String> = db
        .prepare(
            "SELECT sql FROM src.sqlite_master WHERE sql IS NOT NULL \
             AND name NOT LIKE 'sqlite_%' \
             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, rowid",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()
        })
        .map_err(|why| why.to_string())?;
    for sql in &schema {
        run(sql)?;
    }
    let version: i64 = db
        .query_row("PRAGMA src.user_version", [], |row| row.get(0))
        .map_err(|why| why.to_string())?;
    run(&format!("PRAGMA main.user_version = {version}"))?;
    run("CREATE TEMP TABLE keep (id TEXT PRIMARY KEY)")?;
    if !session.is_empty() {
        db.execute("INSERT INTO temp.keep VALUES (?1)", [session])
            .map_err(|why| why.to_string())?;
    }
    let tables = tables(&db)?;
    let has = |table: &str, column: &str| {
        tables
            .iter()
            .any(|(name, columns)| name == table && columns.iter().any(|c| c == column))
    };
    // The sessions started from a kept one (OpenCode's sub-agents), at any depth.
    let parents: Vec<&str> = ["session", "session_v2"]
        .into_iter()
        .filter(|table| has(table, "parent_id"))
        .collect();
    loop {
        let mut added = 0;
        for table in &parents {
            added += db
                .execute(
                    &format!(
                        "INSERT OR IGNORE INTO temp.keep SELECT id FROM src.\"{table}\" \
                         WHERE parent_id IN (SELECT id FROM temp.keep)"
                    ),
                    [],
                )
                .map_err(|why| why.to_string())?;
        }
        if added == 0 {
            break;
        }
    }
    for (table, columns) in &tables {
        let has_column = |column: &str| columns.iter().any(|c| c == column);
        let kept = "(SELECT id FROM temp.keep)";
        let rows = if has_column("session_id") {
            format!("session_id IN {kept}")
        } else if matches!(table.as_str(), "session" | "session_v2") {
            format!("id IN {kept}")
        } else if has_column("aggregate_id") {
            // OpenCode's events are filed by the session they are of.
            format!("aggregate_id NOT LIKE 'ses%' OR aggregate_id IN {kept}")
        } else {
            "1".to_owned()
        };
        run(&format!(
            "INSERT INTO main.\"{table}\" SELECT * FROM src.\"{table}\" WHERE {rows}"
        ))?;
    }
    let sequence = |schema: &str| -> Result<bool, String> {
        db.query_row(
            &format!("SELECT count(*) FROM {schema}.sqlite_master WHERE name = 'sqlite_sequence'"),
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .map_err(|why| why.to_string())
    };
    if sequence("src")? && sequence("main")? {
        run("INSERT INTO main.sqlite_sequence SELECT * FROM src.sqlite_sequence")?;
    }
    let kept = if has("session", "id") {
        db.query_row("SELECT count(*) FROM main.session", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|why| why.to_string())?
    } else {
        0
    };
    run("COMMIT; DETACH DATABASE src; DROP TABLE temp.keep;")?;
    let mode: String = db
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(|why| why.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(format!("journal mode {mode}, not WAL"));
    }
    drop(db);
    Ok(usize::try_from(kept).unwrap_or(0))
}

/// A copy of the whole shared database at `part`, in WAL mode: what [`seed`] makes when the
/// agent's rows could not be copied. Says how many sessions it holds.
fn whole(shared: &Path, part: &Path) -> Result<usize, String> {
    let db = Connection::open_with_flags(shared, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|why| format!("{}: {why}", shared.display()))?;
    db.busy_timeout(Duration::from_secs(30))
        .map_err(|why| why.to_string())?;
    db.execute("VACUUM INTO ?1", [part.to_string_lossy()])
        .map_err(|why| format!("copying {}: {why}", shared.display()))?;
    drop(db);
    let db = Connection::open(part).map_err(|why| why.to_string())?;
    let mode: String = db
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(|why| why.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(format!("journal mode {mode}, not WAL"));
    }
    db.query_row("SELECT count(*) FROM session", [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|count| usize::try_from(count).unwrap_or(0))
    .map_err(|why| why.to_string())
}

/// Each table of the shared database with its columns.
fn tables(db: &Connection) -> Result<Vec<(String, Vec<String>)>, String> {
    let names: Vec<String> = db
        .prepare(
            "SELECT name FROM src.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()
        })
        .map_err(|why| why.to_string())?;
    names
        .into_iter()
        .map(|name| {
            let columns = db
                .prepare(&format!("PRAGMA src.table_info(\"{name}\")"))
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get::<_, String>(1))?
                        .collect::<Result<Vec<_>, _>>()
                })
                .map_err(|why| why.to_string())?;
            Ok((name, columns))
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clarp-opencode-store-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A shared database shaped as OpenCode 1.18 keeps one, with three sessions: `ses_a`, its
    /// sub-agent's `ses_a1`, and another agent's `ses_b`.
    fn shared(dir: &Path) -> PathBuf {
        let path = dir.join("shared.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;
             -- Before the table its key names, as in OpenCode's own database.
             CREATE TABLE project_directory (project_id TEXT NOT NULL, directory TEXT,
                FOREIGN KEY (project_id) REFERENCES project(id) ON DELETE CASCADE);
             CREATE TABLE project (id TEXT PRIMARY KEY);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                parent_id TEXT, title TEXT NOT NULL,
                FOREIGN KEY (project_id) REFERENCES project(id) ON DELETE CASCADE);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT,
                FOREIGN KEY (session_id) REFERENCES session(id) ON DELETE CASCADE);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL,
                session_id TEXT NOT NULL, data TEXT,
                FOREIGN KEY (message_id) REFERENCES message(id) ON DELETE CASCADE);
             CREATE TABLE event_sequence (aggregate_id TEXT PRIMARY KEY, seq INTEGER);
             CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL,
                FOREIGN KEY (aggregate_id) REFERENCES event_sequence(aggregate_id)
                ON DELETE CASCADE);
             CREATE TABLE credential (id TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE migration (id TEXT PRIMARY KEY);
             CREATE INDEX message_session ON message (session_id);
             PRAGMA user_version = 7;
             INSERT INTO project VALUES ('p');
             INSERT INTO project_directory VALUES ('p', '/work');
             INSERT INTO credential VALUES ('c', 'kept');
             INSERT INTO migration VALUES ('m1');
             INSERT INTO session VALUES ('ses_a', 'p', NULL, 'A'), ('ses_a1', 'p', 'ses_a', 'A1'),
                ('ses_b', 'p', NULL, 'B');
             INSERT INTO message VALUES ('ma', 'ses_a', 'hi'), ('ma1', 'ses_a1', 'sub'),
                ('mb', 'ses_b', 'other');
             INSERT INTO part VALUES ('pa', 'ma', 'ses_a', 'x'), ('pb', 'mb', 'ses_b', 'y');
             INSERT INTO event_sequence VALUES ('ses_a', 1), ('ses_b', 1);
             INSERT INTO event VALUES ('ea', 'ses_a'), ('eb', 'ses_b');",
        )
        .unwrap();
        path
    }

    fn ids(db: &Connection, sql: &str) -> Vec<String> {
        db.prepare(sql)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn an_agent_takes_its_own_session_along_and_nothing_of_another() {
        let dir = scratch("seed");
        let shared = shared(&dir);
        let agent = dir.join("agents").join("a1");
        assert_eq!(
            seed(&shared, &agent, "ses_a").unwrap(),
            Seeded::Made { sessions: 2 }
        );
        let db = Connection::open(database(&agent)).unwrap();
        assert_eq!(
            ids(&db, "SELECT id FROM session ORDER BY id"),
            ["ses_a", "ses_a1"]
        );
        assert_eq!(
            ids(&db, "SELECT id FROM message ORDER BY id"),
            ["ma", "ma1"]
        );
        assert_eq!(ids(&db, "SELECT id FROM part"), ["pa"]);
        assert_eq!(ids(&db, "SELECT id FROM event"), ["ea"]);
        assert_eq!(ids(&db, "SELECT value FROM credential"), ["kept"]);
        assert_eq!(
            ids(&db, "SELECT directory FROM project_directory"),
            ["/work"]
        );
        assert_eq!(ids(&db, "SELECT id FROM migration"), ["m1"]);
        // As OpenCode keeps it: in WAL mode, its indexes and version with it.
        assert_eq!(ids(&db, "PRAGMA journal_mode"), ["wal"]);
        assert_eq!(
            ids(
                &db,
                "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL"
            ),
            ["message_session"]
        );
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 7);
        // The shared database is as it was.
        let before = Connection::open(&shared).unwrap();
        assert_eq!(ids(&before, "SELECT id FROM session").len(), 3);
        drop((db, before));
        // Once made, it is the agent's: never made again.
        assert_eq!(seed(&shared, &agent, "ses_b").unwrap(), Seeded::There);
        let leftovers: Vec<_> = std::fs::read_dir(home(&agent))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(leftovers, [std::ffi::OsString::from("opencode.db")]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_agent_without_a_session_gets_the_tables_and_no_session() {
        let dir = scratch("fresh");
        let agent = dir.join("agent");
        // No shared database: OpenCode makes the agent's itself, in the folder made for it.
        assert_eq!(
            seed(&dir.join("missing.db"), &agent, "ses_a").unwrap(),
            Seeded::Nothing
        );
        assert!(!database(&agent).exists());
        assert!(home(&agent).is_dir());
        // A shared database: its tables and migrations, none of its sessions.
        let shared = shared(&dir);
        assert_eq!(
            seed(&shared, &agent, "").unwrap(),
            Seeded::Made { sessions: 0 }
        );
        let db = Connection::open(database(&agent)).unwrap();
        assert!(ids(&db, "SELECT id FROM session").is_empty());
        assert!(ids(&db, "SELECT id FROM event").is_empty());
        assert_eq!(ids(&db, "SELECT id FROM migration"), ["m1"]);
        assert_eq!(ids(&db, "SELECT id FROM project"), ["p"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_turn_and_the_reader_are_told_the_same_place() {
        let agent = Path::new("/data/agents/a1");
        let [(db_key, db), (home_key, dir)] = env(agent);
        assert_eq!(
            (db_key.as_str(), db.as_str()),
            (DB_ENV, "/data/agents/a1/opencode/opencode.db")
        );
        assert_eq!(
            (home_key.as_str(), dir.as_str()),
            (HOME_ENV, "/data/agents/a1/opencode")
        );
        assert_eq!(Path::new(&dir).join(FILE), Path::new(&db));
    }
}
